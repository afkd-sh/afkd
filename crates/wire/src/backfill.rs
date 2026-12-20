//! The on-attach run backfill's reads: a local `afk top` client folds each service's persisted
//! runs into its card's run tree, peek and log before live events stream in, since the daemon
//! keeps no ring and the run files are the only source. It reuses the live readers and folds, so
//! there is no parallel logic. The tree reads the newest daemon generation of run dirs, up to
//! the tree's own [`TRACE_TREE_CAPACITY`]; the log the latest run only. Both run for a busy
//! service too: the tree's same-id `Opened` no-op and the log's [`LogSeam`](afkd_tui::LogSeam) make
//! the overlap with the live stream fold once. A TCP client has no path, so the daemon performs
//! this same read and serves it as backfill frames ([`served_backfill_lines`]); only who reads
//! the file differs, so the reads sit here, below both, and the client's fold is
//! `afkd_client::backfill`. The daemon's two boot seeds live here as well, so the daemon and a
//! client share one definition of a run ([`is_run_node`]). Each service's seeds have one
//! source: a `keep_runs Always` service's kept dirs, which are its whole history, and any other
//! service's [`RunTally`] entry, the durable count the daemon keeps, since its kept dirs hold
//! only its failures. Best-effort throughout. Every reader reads a service's runs off its
//! [`RunBases`]: the kept `<state dir>/runs`, and the live `<temp>/afkd/runs` a run that keeps
//! no dir of its own runs under until it ends.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use afkd_engine::log::{RUN_LOG_FILE, TRACE_FILE};
use afkd_engine::logtext::sanitize_log_line;
use afkd_engine::step::RunVerdict;
use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent};
use afkd_tui::{LOG_RING_CAPACITY, TRACE_TREE_CAPACITY};
use serde::{Deserialize, Serialize};

use crate::convert::{stamp_to_wire, trace_event_to_wire};
use crate::logfile;
use crate::paths::{self, RUNS_LEAF};
use crate::proto::{BackfillLog, Frame, ServiceState, Trace};
use crate::tracefile::{self, RunSpan};
use crate::transport::framed;

/// Where one daemon's run dirs sit: the kept base a finished run persists under, and the live
/// base a run that keeps no dir of its own (`keep_runs On_Fail`, `persist_runs false`) runs
/// under until it ends. A run is read from either, so one still in flight lists, traces and
/// backfills like a kept one. `None` reads nothing there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunBases {
    /// The kept base, `<state dir>/runs`.
    pub kept: Option<PathBuf>,
    /// The live base, `<temp>/afkd/runs`.
    pub live: Option<PathBuf>,
}

impl RunBases {
    /// This process's bases, off its state dir and its temp dir: the daemon builds its own
    /// with it, and so does every local reader, so both read by one rule.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            kept: paths::state_dir().map(|state| state.join(RUNS_LEAF)),
            live: Some(paths::ephemeral_runs_base(&std::env::temp_dir())),
        }
    }

    /// Bases with no live one, `base` the kept `runs/`: a test over one corpus reads only it.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn kept(base: impl Into<PathBuf>) -> Self {
        Self {
            kept: Some(base.into()),
            live: None,
        }
    }

    /// One service's dirs under both bases, `segment` already folded through `name_segment`.
    #[must_use]
    pub fn segment(&self, segment: &str) -> ServiceRuns {
        ServiceRuns {
            kept: self.kept.as_ref().map(|base| base.join(segment)),
            live: self.live.as_ref().map(|base| base.join(segment)),
        }
    }
}

/// One service's run dirs, kept first: what every run reader lists through
/// [`recent_run_dirs`].
#[derive(Debug, Clone)]
pub struct ServiceRuns {
    kept: Option<PathBuf>,
    live: Option<PathBuf>,
}

impl ServiceRuns {
    /// One service's kept dir alone: a test over one corpus reads only it.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn kept(dir: impl Into<PathBuf>) -> Self {
        Self {
            kept: Some(dir.into()),
            live: None,
        }
    }

    /// Whether either dir exists.
    pub(crate) fn exists(&self) -> bool {
        [&self.kept, &self.live]
            .into_iter()
            .flatten()
            .any(|dir| dir.is_dir())
    }
}

/// The tree backfill's window for one service: the run dirs it folds and their events, both
/// oldest first, read once. The last dir is also the log tail's anchor, never a second picker.
#[derive(Debug)]
pub struct TreeBackfill {
    /// The run-bearing run dirs, oldest first.
    pub dirs: Vec<PathBuf>,
    /// Their events, concatenated in the same order.
    pub events: Vec<TraceEvent>,
}

/// One candidate run dir's trace, read once, with the id facts the window walk votes on.
struct RunTrace {
    /// Every event the dir's `trace.jsonl` parsed to, in write order.
    events: Vec<TraceEvent>,
    /// The lowest and highest `Opened` id in the run.
    min_id: u64,
    max_id: u64,
    /// How many nodes the run contributes.
    nodes: usize,
}

/// The tree backfill window for one service, oldest first: the one seam the local read and
/// the daemon's served burst share, so a remote tree spans the same runs. It holds what a
/// client connected since the generation began holds. Walking newest first, a runless
/// lifecycle dir is skipped without voting, so after a reload the previous generation's runs
/// still show; the walk stops before a dir whose ids regress to or above the kept floor, a
/// re-minted allocator; and it stops after the dir reaching [`TRACE_TREE_CAPACITY`], since the
/// fold evicts a superset down to exactly what a connected client keeps. The generation stop
/// is an optimisation, the fold's own guard the boundary, so an equal-mtime pair it cannot
/// order just truncates the history.
#[must_use]
pub fn tree_backfill_window(service_runs: &ServiceRuns) -> TreeBackfill {
    let mut kept: Vec<(PathBuf, Vec<TraceEvent>)> = Vec::new();
    // The generation's retained floor.
    let mut oldest_min = u64::MAX;
    let mut nodes = 0usize;
    for dir in recent_run_dirs(service_runs, usize::MAX).into_iter().rev() {
        let Some(run) = read_run_trace(&dir) else {
            continue;
        };
        if run.max_id >= oldest_min {
            break;
        }
        nodes += run.nodes;
        oldest_min = run.min_id;
        kept.push((dir, run.events));
        if nodes >= TRACE_TREE_CAPACITY {
            break;
        }
    }
    kept.reverse();
    let mut window = TreeBackfill {
        dirs: Vec::with_capacity(kept.len()),
        events: Vec::new(),
    };
    for (dir, events) in kept {
        window.dirs.push(dir);
        window.events.extend(events);
    }
    window
}

/// Reads one candidate run dir's `trace.jsonl` once, or `None` when it records no run.
fn read_run_trace(dir: &Path) -> Option<RunTrace> {
    if !is_real_run_dir(dir) {
        return None;
    }
    let events = tracefile::read_trace_events(&dir.join(TRACE_FILE));
    let mut min_id = u64::MAX;
    let mut max_id = 0;
    let mut nodes = 0usize;
    let mut ran = false;
    for ev in &events {
        if let TraceEvent::Opened { node, .. } = ev {
            min_id = min_id.min(node.id);
            max_id = max_id.max(node.id);
            nodes += 1;
        }
        ran |= is_run_node(ev);
    }
    ran.then_some(RunTrace {
        events,
        min_id,
        max_id,
        nodes,
    })
}

/// The on-attach run backfill for `services` (`(name, busy)` pairs) as framed lines, read
/// off the daemon's own `run_bases` for a TCP client, so a run in flight in the daemon's temp
/// dir is served whatever the client's own temp dir: per service the tree
/// ([`Frame::Backfill`]) then the log tail ([`Frame::BackfillLog`]), in the order a local
/// client's fold (`afkd_client::backfill::backfill_latest_runs`) reads them. Built on the readers
/// that fold reads through (the same window, the same newest real-run dir,
/// [`sanitize_log_line`]), so local and remote fold byte-identical content. Best-effort: an
/// unreadable file yields fewer lines.
#[must_use]
pub fn served_backfill_lines(bases: &RunBases, services: &[(String, bool)]) -> Vec<Arc<str>> {
    let mut lines = Vec::new();
    for (service, busy) in services {
        // The same name folding `scratch_root` wrote with.
        let service_runs = bases.segment(&afkd_lang::name_segment(service));
        let window = tree_backfill_window(&service_runs);
        // What the wire does not carry, an agent's text and a step's failure, is left out.
        for event in window.events.into_iter().filter_map(trace_event_to_wire) {
            lines.push(framed(&Frame::Backfill(Trace {
                service: service.clone(),
                event,
            })));
        }
        // The log tail, after the tree and before the live stream, off the exact dir the tree
        // ended on. `busy` and `last` let the client arm its seam from the served texts.
        if let Some(run_dir) = window.dirs.last() {
            let tail = logfile::tail_run_log(&run_dir.join(RUN_LOG_FILE), LOG_RING_CAPACITY);
            let last_i = tail.len().saturating_sub(1);
            for (i, (stamp, line)) in tail.into_iter().enumerate() {
                lines.push(framed(&Frame::BackfillLog(BackfillLog {
                    service: service.clone(),
                    stamp: stamp_to_wire(stamp),
                    line: sanitize_log_line(&line),
                    busy: *busy,
                    last: i == last_i,
                })));
            }
        }
    }
    lines
}

/// When a run last wrote output: the newest of its two files' mtimes, or `None`. Absolute,
/// since the run listing puts it on the wire and no client subtracts its clock from another
/// host's.
fn recorded_activity_at(run_dir: &Path) -> Option<SystemTime> {
    [RUN_LOG_FILE, TRACE_FILE]
        .iter()
        .filter_map(|f| std::fs::metadata(run_dir.join(f)).ok()?.modified().ok())
        .max()
}

/// The age of a run's last written output. Same-machine `now − mtime`, safe because its one
/// caller, the daemon's boot seed, reads its own disk.
#[must_use]
pub fn recorded_activity_age(run_dir: &Path) -> Option<Duration> {
    let mtime = recorded_activity_at(run_dir)?;
    // A file in the future saturates to zero.
    Some(
        SystemTime::now()
            .duration_since(mtime)
            .unwrap_or(Duration::ZERO),
    )
}

/// Whether `path` is a real run dir, holding a `trace.jsonl`; an abandoned arming dir with only
/// a `run.log` is not. Presence, not parseability.
fn is_real_run_dir(path: &Path) -> bool {
    path.is_dir() && path.join(TRACE_FILE).is_file()
}

/// Whether one trace event is a run's: an `Opened` that is no sandbox or worktree wrapper, or
/// a `Failed`, which only a body that ran can say: a run that faulted before any step opened
/// has no node, and its failure is what makes it a run. The one definition every run reader
/// shares.
fn is_run_node(ev: &TraceEvent) -> bool {
    matches!(
        ev,
        TraceEvent::Opened { node, .. }
            if !matches!(node.kind, NodeKind::Sandbox | NodeKind::Worktree)
    ) || matches!(ev, TraceEvent::Failed { .. })
}

/// Whether `path` recorded a real run: a real run dir whose trace holds a run node. An empty
/// `init` or `cleanup` under a sandbox persists a lone wrapper, which reads as no run.
fn records_a_run(path: &Path) -> bool {
    is_real_run_dir(path)
        && tracefile::read_trace_events(&path.join(TRACE_FILE))
            .iter()
            .any(is_run_node)
}

/// A service's newest `n` real run dirs across both its dirs, oldest first, ordered by mtime
/// with a name tiebreak: the run grammar's `-<ms>` conflict segment makes lexical order wrong
/// within a second. A run in both, which a failed run is while it is copied from the live dir
/// to the kept one, is read once, from the kept dir; a kept copy with no `trace.jsonl` yet is
/// not a real run dir, so the live one stands in for it. Only stats, never reads a trace.
fn recent_run_dirs(service_runs: &ServiceRuns, n: usize) -> Vec<PathBuf> {
    let mut dirs: Vec<(SystemTime, std::ffi::OsString, PathBuf)> = Vec::new();
    let mut seen: HashSet<std::ffi::OsString> = HashSet::new();
    for base in [&service_runs.kept, &service_runs.live]
        .into_iter()
        .flatten()
    {
        let Ok(read) = std::fs::read_dir(base) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !is_real_run_dir(&entry.path()) || !seen.insert(entry.file_name()) {
                continue;
            }
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            dirs.push((mtime, entry.file_name(), entry.path()));
        }
    }
    dirs.sort_by(|(at, an, _), (bt, bn, _)| (at, an).cmp(&(bt, bn)));
    if dirs.len() > n {
        dirs.drain(0..dirs.len() - n);
    }
    dirs.into_iter().map(|(_, _, path)| path).collect()
}

/// The newest run dir that recorded a run, for the daemon's boot activity seed: an arming dir
/// or a runless lifecycle dir's instant is not activity. Uncapped, unlike the window, since the
/// last real run may sit past its generation stop; bounded by stopping at the first run found.
#[must_use]
pub fn newest_recorded_run_dir(service_runs: &ServiceRuns) -> Option<PathBuf> {
    recent_run_dirs(service_runs, usize::MAX)
        .into_iter()
        .rev()
        .find(|dir| records_a_run(dir))
}

/// One listed run: its dir name, when it last wrote, and its verdict. A run that has not ended
/// has no verdict and still lists: it is the one an operator most wants to `trace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEntry {
    /// The run dir's name, the `<run>` of an `afk trace` argument.
    pub(crate) run: String,
    /// When the run last wrote output; `None` when unstattable.
    pub(crate) at: Option<SystemTime>,
    /// `(verdict, elapsed_ms)`, `None` for a run that has not ended.
    pub verdict: Option<(RunVerdict, u64)>,
    /// The lane an unended run's `with queue(…)` block is waiting on, the newest one opened
    /// and not closed; `None` for an ended run or one waiting on nothing.
    pub(crate) waiting: Option<String>,
}

/// A service's newest `n` run-bearing dirs, newest first: the reader behind `afk runs`, from
/// the same primitives as the backfill and the seeds. Capped after the run filter, or `n`
/// newer arming dirs would hide every run.
#[must_use]
pub fn run_listing(service_runs: &ServiceRuns, n: usize) -> Vec<RunEntry> {
    recent_run_dirs(service_runs, usize::MAX)
        .into_iter()
        .rev()
        .filter(|dir| records_a_run(dir))
        .take(n)
        .map(|dir| {
            let (events, span, _) = tracefile::read_trace_and_span(&dir.join(TRACE_FILE));
            let verdict = verdict_of(&events, span);
            RunEntry {
                run: dir
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                at: recorded_activity_at(&dir),
                waiting: verdict.is_none().then(|| waiting_lane(&events)).flatten(),
                verdict,
            }
        })
        .collect()
}

/// The services with a run corpus: the on-disk segments under either base, sorted and each
/// once. Not registry names, since the fold is not reversible, which is what lets a pool copy
/// list. A service sits below its package's path (`harbor/webapp.build_service`) and its
/// configuration's root (`develop/builder`, `develop/harbor/webapp.build_service`): a dir
/// that holds no run may be one of those, so its child dirs are segments too, as
/// `<parent>/<child>` at every depth up to [`MAX_SEGMENT_DEPTH`], and one of them that holds no
/// run lists no row. A dot dir is no service at any level, such as a configuration's `.work`.
pub(crate) fn service_segments(bases: &RunBases) -> Vec<String> {
    let mut segments = Vec::new();
    for base in [&bases.kept, &bases.live].into_iter().flatten() {
        segments_below(base, None, 1, &mut segments);
    }
    segments.sort();
    segments.dedup();
    segments
}

/// How many levels of dirs below a runs base [`service_segments`] reads: a configuration and a
/// package path of up to five segments, the last of which is the dir `<leaf>.<service>`, so the
/// service is no level of its own.
const MAX_SEGMENT_DEPTH: usize = 6;

/// Adds the child dirs of `dir`, the dir `prefix` names, at `depth` levels below the base, as
/// segments, and goes into each that holds no real run dir while `depth` is within
/// [`MAX_SEGMENT_DEPTH`].
fn segments_below(dir: &Path, prefix: Option<&str>, depth: usize, out: &mut Vec<String>) {
    for child in child_dirs(dir) {
        let segment = afkd_lang::qualified(prefix, &child);
        let path = dir.join(&child);
        let holds_run = child_dirs(&path)
            .iter()
            .any(|grandchild| is_real_run_dir(&path.join(grandchild)));
        if !holds_run && depth < MAX_SEGMENT_DEPTH {
            segments_below(&path, Some(&segment), depth + 1, out);
        }
        out.push(segment);
    }
}

/// The names of `dir`'s child dirs, dot dirs left out; none when it does not read.
fn child_dirs(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// One service's run counts: the four counters the attach snapshot carries. Counters, not an
/// average, so post-attach runs land on top; the verdict halves never exceed the totals, so
/// the client's derivations cannot underflow. Persistable, since the daemon's [`RunTally`]
/// keeps it across a restart.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHistory {
    /// Completed runs on record, both verdicts.
    pub runs_total: u64,
    /// How many of those faulted.
    pub run_failures_total: u64,
    /// Cumulative wall time of all completed runs.
    pub run_time_total_ms: u64,
    /// Cumulative wall time of the successful ones only.
    pub ok_run_time_total_ms: u64,
}

impl RunHistory {
    /// Counts one completed run: the one definition of how a run counts, shared by the fold of
    /// run dirs and the daemon's tally. A parked run is no failure, nor is a stopped one: the
    /// live edge reports both as `RunOk`, so callers pass `failed = false` for them.
    pub fn add_run(&mut self, failed: bool, elapsed_ms: u64) {
        self.runs_total += 1;
        self.run_time_total_ms += elapsed_ms;
        if failed {
            self.run_failures_total += 1;
        } else {
            self.ok_run_time_total_ms += elapsed_ms;
        }
    }
}

/// One service's durable tally: its [`RunHistory`] and when its last run ended. The daemon
/// records it at the end of every run, whatever the service's `keep_runs`, and a restarted
/// daemon seeds a service that does not keep every run from it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTally {
    /// The service's run counts, flattened into the entry.
    #[serde(flatten)]
    pub history: RunHistory,
    /// Epoch milliseconds at which the service's last run ended.
    pub last_activity_ms: u64,
}

/// The daemon's run corpus as its two boot seeds read it: its [`RunBases`], the services whose
/// kept run dirs are every run they made, and the tally read at boot. Each service has one
/// source. A `keep_runs Always` service keeps every run, so its kept dirs are its whole history
/// and its tally entry is never read, so no run counts twice. Any other service keeps only its
/// failures, which would count every run as a fault and date its last activity to its last
/// failure, so it seeds from its tally entry instead. A run any service still has in flight on
/// the live base is its newest activity all the same.
#[derive(Debug, Clone, Default)]
pub struct RunCorpus {
    /// The daemon's kept and live bases.
    pub bases: RunBases,
    /// The registry names of the services under `keep_runs Always`.
    pub keeps_every_run: HashSet<String>,
    /// The tally the previous daemons left, by registry name, read once at boot.
    pub tallies: HashMap<String, RunTally>,
}

impl RunCorpus {
    /// The dirs that are `name`'s whole run history: its kept dir, for a service that keeps
    /// every run, and `None` for any other. A run in flight is not history yet.
    pub(crate) fn history_runs(&self, name: &str) -> Option<ServiceRuns> {
        self.keeps_every_run.contains(name).then(|| ServiceRuns {
            live: None,
            ..self.service_runs(name)
        })
    }

    /// The dirs that date `name`'s last activity: its live dir, and its kept dir too for a
    /// service that keeps every run.
    #[must_use]
    pub fn activity_runs(&self, name: &str) -> ServiceRuns {
        let mut runs = self.service_runs(name);
        if !self.keeps_every_run.contains(name) {
            runs.kept = None;
        }
        runs
    }

    /// The age of `name`'s last run by its tally, or `None` for a service that keeps every
    /// run, whose dirs date it, or one with no entry. A stamp in the future saturates to zero,
    /// as [`recorded_activity_age`] does.
    #[must_use]
    pub fn tallied_activity_age(&self, name: &str) -> Option<Duration> {
        if self.keeps_every_run.contains(name) {
            return None;
        }
        let tally = self.tallies.get(name)?;
        Some(Duration::from_millis(
            crate::status::now_ms().saturating_sub(tally.last_activity_ms),
        ))
    }

    /// `name`'s dirs under both bases. The registry name and the run dir are one identity,
    /// through `name_segment`.
    fn service_runs(&self, name: &str) -> ServiceRuns {
        self.bases.segment(&afkd_lang::name_segment(name))
    }
}

/// Seeds each service's [`RunHistory`], the daemon's boot seed for the snapshot's counters, so a
/// client's first frame knows how long a run usually takes. One source per service: a service
/// that keeps every run folds its whole run history off its kept dirs, and any other takes its
/// tally entry's counts, since its dirs hold only its failures. Read once, before anything
/// arms, so it cannot double count with the live fold, and outside the registry lock. A
/// non-empty `init` counts as a run in the fold, the cost of one definition of a run across
/// both readers: it pulls `Avg run time` down for a service that re-runs its `init` on every
/// reload. A service with no runs on record gets no key.
#[must_use]
pub fn run_history_seed(corpus: &RunCorpus, seed: &[ServiceState]) -> HashMap<String, RunHistory> {
    seed.iter()
        .filter_map(|s| {
            let history = match corpus.history_runs(&s.name) {
                Some(service_runs) => {
                    let mut history = RunHistory::default();
                    for dir in recent_run_dirs(&service_runs, usize::MAX) {
                        let Some((verdict, elapsed_ms)) = run_verdict(&dir) else {
                            continue;
                        };
                        history.add_run(verdict == RunVerdict::Failed, elapsed_ms);
                    }
                    history
                }
                None => corpus.tallies.get(&s.name)?.history,
            };
            // No key rather than a fabricated "0 runs" entry.
            (history.runs_total > 0).then(|| (s.name.clone(), history))
        })
        .collect()
}

/// One run dir's `(verdict, elapsed_ms)`, or `None` when it records no countable run: no
/// run node, or a run begun and not ended (in flight, or its daemon went away; between two
/// top-level steps every root is closed, so only the end record says it is over). An ended run
/// takes its end record's verdict, mapped as the live edge maps it, so both halves agree. A
/// trace from before the records falls back to its roots: their summed time, failed iff any
/// failed or was killed, uncountable if any never closed.
fn run_verdict(dir: &Path) -> Option<(RunVerdict, u64)> {
    let (events, span, _) = tracefile::read_trace_and_span(&dir.join(TRACE_FILE));
    verdict_of(&events, span)
}

/// [`run_verdict`] over a run dir's trace already read.
fn verdict_of(events: &[TraceEvent], span: RunSpan) -> Option<(RunVerdict, u64)> {
    if !events.iter().any(is_run_node) {
        return None;
    }
    match span {
        RunSpan::Ended {
            verdict,
            elapsed_ms,
        } => return Some((verdict, elapsed_ms)),
        RunSpan::Begun => return None,
        RunSpan::Unrecorded => {}
    }
    let mut roots: Vec<(u64, Option<(NodeStatus, u64)>)> = Vec::new();
    for ev in events {
        match ev {
            TraceEvent::Opened { node, .. } if node.parent.is_none() => {
                roots.push((node.id, None));
            }
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                ..
            } => {
                if let Some((_, close)) = roots.iter_mut().find(|(root, _)| root == id) {
                    *close = Some((*status, *elapsed_ms));
                }
            }
            _ => {}
        }
    }
    if roots.is_empty() {
        return None;
    }
    let mut elapsed_ms = 0;
    let mut succeeded = true;
    for (_, close) in &roots {
        // One unclosed root and the whole run is uncountable.
        let (status, root_ms) = (*close)?;
        elapsed_ms += root_ms;
        succeeded &= !matches!(status, NodeStatus::Failed | NodeStatus::Killed);
    }
    let verdict = if succeeded {
        RunVerdict::Ok
    } else {
        RunVerdict::Failed
    };
    Some((verdict, elapsed_ms))
}

/// The lane of the newest `QueueWait` node `events` opened and never closed: what a run that
/// has not ended is waiting on, or `None`.
fn waiting_lane(events: &[TraceEvent]) -> Option<String> {
    let mut open: Vec<(u64, &str)> = Vec::new();
    for ev in events {
        match ev {
            TraceEvent::Opened { node, .. } if node.kind == NodeKind::QueueWait => {
                open.push((node.id, &node.label));
            }
            TraceEvent::Closed { id, .. } => open.retain(|(wait, _)| wait != id),
            _ => {}
        }
    }
    open.last().map(|(_, lane)| (*lane).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent, TraceSink};

    use crate::testutil::backfill::{
        close_ev, cmd_under_scope_events, in_progress_events, open_ev, open_kind_ev,
        scope_wrapper_events, service_state, trace_sink_at, write_abandoned_dir, write_run,
        write_trace_run,
    };
    use crate::testutil::set_mtime;

    /// How a fixture run is bracketed by the run's own records: `None` writes none (a trace
    /// from before the records existed), `Some(end)` begins the run and, when `end` is
    /// `Some((verdict, elapsed_ms))`, ends it — see [`write_bracketed_run`].
    type Bracket = Option<Option<(RunVerdict, u64)>>;

    /// [`write_trace_run`] with the run's own records, as the runner writes them: begun before
    /// `events`, and ended after them when `ended` is `Some((verdict, elapsed_ms))` — `None`
    /// leaves a run that has not ended.
    fn write_bracketed_run(
        home: &Path,
        service: &str,
        run: &str,
        events: &[TraceEvent],
        ended: Option<(RunVerdict, u64)>,
    ) -> PathBuf {
        let (run_dir, sink) = trace_sink_at(home, service, run);
        sink.run_began("main");
        for ev in events {
            sink.emit(ev.clone());
        }
        if let Some((verdict, elapsed_ms)) = ended {
            sink.run_ended(verdict, elapsed_ms);
        }
        sink.clear();
        run_dir
    }

    #[test]
    fn newest_recorded_run_dir_picks_the_newest_run_dir() {
        // The daemon boot seed's picker: `newest_recorded_run_dir` walks the service's dirs
        // newest→older and returns the first that recorded a run — sharing the tree's own run
        // filter and the tree's own (mtime, name) order. So over a base holding several runs,
        // a stray file, and an abandoned trace-less dir that is the **newest** by mtime, it returns
        // exactly the newest *recorded* run — never the abandoned dir (whose arm instant is not
        // activity), and never the lexically-last name (the run grammar's `-<ms>`
        // conflict segment sits before the kind suffix, so `…-120829-405-m` sorts *before* the
        // earlier `…-120829-m`: name order is not chronological).
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        let oldest = write_run(home.path(), "web", "260716-093015-m");
        let natural = write_run(home.path(), "web", "260716-120829-m");
        let conflict = write_run(home.path(), "web", "260716-120829-405-m");
        let abandoned = write_abandoned_dir(home.path(), "web", "260716-120830");
        set_mtime(&oldest, 1_000);
        set_mtime(&natural, 2_000);
        set_mtime(&conflict, 3_000); // the newest *recorded* run, though its name sorts earlier
        set_mtime(&abandoned, 4_000); // newest by mtime, yet trace-less
                                      // A stray file is not a run dir and never wins.
        std::fs::write(base.join("stray"), "").expect("touch file");

        assert_eq!(
            newest_recorded_run_dir(&ServiceRuns::kept(&base)).as_ref(),
            Some(&conflict),
            "the newest run wins over the abandoned newest and the later name",
        );
        // The tree folds these same run dirs; its newest entry is the seed's pick — one
        // definition of "a real run" shared by both paths.
        assert_eq!(
            newest_recorded_run_dir(&ServiceRuns::kept(&base)).as_ref(),
            tree_backfill_window(&ServiceRuns::kept(&base)).dirs.last(),
            "the picker is the tree window's newest entry, not a second reader",
        );

        // Missing / empty / abandoned-only dirs yield None → the seed writes no key → blank.
        assert!(newest_recorded_run_dir(&ServiceRuns::kept(home.path().join("absent"))).is_none());
        let empty = home.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir empty");
        assert!(newest_recorded_run_dir(&ServiceRuns::kept(&empty)).is_none());
        let arming = tempfile::tempdir().expect("tempdir");
        write_abandoned_dir(arming.path(), "fresh", "260716-120830");
        assert!(
            newest_recorded_run_dir(&ServiceRuns::kept(
                arming.path().join(RUNS_LEAF).join("fresh")
            ))
            .is_none(),
            "a service whose only dir is a minted arming dir has no real run",
        );
    }

    #[test]
    fn records_a_run_needs_a_non_scope_node() {
        // The content gate: a run dir whose trace holds only a scope wrapper — a lone
        // `sandbox` (an empty `init`/`cleanup` under `in_sandbox`) or a lone
        // `worktree` — is **not** a run; a `cmd` work node under that same wrapper **is**. A
        // trace-less dir (the abandoned arming dir) fails the cheap first gate before any read.
        let home = tempfile::tempdir().expect("tempdir");
        let sandbox = write_trace_run(
            home.path(),
            "lunchbox.digest",
            "260724-073949",
            &scope_wrapper_events(NodeKind::Sandbox),
        );
        let worktree = write_trace_run(
            home.path(),
            "lunchbox.digest",
            "260724-073950",
            &scope_wrapper_events(NodeKind::Worktree),
        );
        let cmd_under_sandbox = write_trace_run(
            home.path(),
            "lunchbox.digest",
            "260724-073951",
            &cmd_under_scope_events(NodeKind::Sandbox),
        );
        let abandoned = write_abandoned_dir(home.path(), "lunchbox.digest", "260724-073952");

        assert!(
            !records_a_run(&sandbox),
            "a lone `sandbox` scope wrapper is no run",
        );
        assert!(
            !records_a_run(&worktree),
            "a lone `worktree` scope wrapper is no run",
        );
        assert!(
            records_a_run(&cmd_under_sandbox),
            "a `cmd` work node under the wrapper is a run",
        );
        assert!(
            !records_a_run(&abandoned),
            "a trace-less arming dir is no run (fails the presence gate first)",
        );
    }

    #[test]
    fn a_run_that_failed_before_any_step_is_a_run_and_reads_its_verdict() {
        // A fault before the first step opens no node, so its `Failed` is what shows a body
        // ran: the run, its own failure the first, or a lone sandbox wrapper's, is listed
        // failed, where the same trace without one is no run.
        let home = tempfile::tempdir().expect("tempdir");
        let failed = |id| TraceEvent::Failed {
            id,
            error: "daemon.afk:6: boom — 失敗".into(),
        };
        let bare = write_bracketed_run(
            home.path(),
            "lunchbox.digest",
            "260724-073949",
            &[failed(None)],
            Some((RunVerdict::Failed, 5)),
        );
        let mut under_sandbox = scope_wrapper_events(NodeKind::Sandbox);
        under_sandbox.push(failed(Some(1)));
        let sandboxed = write_bracketed_run(
            home.path(),
            "lunchbox.digest",
            "260724-073950",
            &under_sandbox,
            Some((RunVerdict::Failed, 9)),
        );
        let empty = write_bracketed_run(
            home.path(),
            "lunchbox.digest",
            "260724-073951",
            &scope_wrapper_events(NodeKind::Sandbox),
            Some((RunVerdict::Ok, 1)),
        );
        assert!(records_a_run(&bare), "a fault before any step is a run");
        assert!(records_a_run(&sandboxed), "so is a wrapper that failed");
        assert!(!records_a_run(&empty), "a wrapper alone is none");
        assert_eq!(run_verdict(&bare), Some((RunVerdict::Failed, 5)));
        assert_eq!(run_verdict(&sandboxed), Some((RunVerdict::Failed, 9)));
        assert_eq!(run_verdict(&empty), None);
    }

    #[test]
    fn recent_run_dirs_orders_skips_and_bounds() {
        // The selection feeding the tree window: oldest→newest by mtime (not name), the newest
        // `n` only, with abandoned (no `trace.jsonl`) dirs and stray files skipped. `n` is the
        // caller's, not a constant of this module's — the window walks uncapped (`usize::MAX`)
        // and stops on its own bounds — so an explicit 8 here pins the capping itself.
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("web");
        std::fs::create_dir_all(&base).expect("mkdir base");

        // Ten trace-bearing run dirs whose **name** order is the reverse of their **mtime**
        // order (r00 is the newest by mtime), so a name-sorted selection would fail here.
        for i in 0..10u64 {
            let run = base.join(format!("r{i:02}"));
            std::fs::create_dir_all(&run).expect("mkdir run");
            std::fs::write(run.join(TRACE_FILE), b"{}\n").expect("write trace");
            set_mtime(&run, 1_000 - i); // r00 = 1000 (newest) … r09 = 991 (oldest)
        }
        // An abandoned run dir with no `trace.jsonl`, mtime newer than every real run — it must
        // never take a slot despite being newest.
        let abandoned = base.join("abandoned");
        std::fs::create_dir_all(&abandoned).expect("mkdir abandoned");
        set_mtime(&abandoned, 9_999);
        // A stray file is not a run dir.
        std::fs::write(base.join("stray"), "").expect("touch stray");

        let dirs = recent_run_dirs(&ServiceRuns::kept(&base), 8);
        let names: Vec<String> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // The newest 8, oldest→newest by mtime: r07 (993) … r00 (1000).
        assert_eq!(
            names,
            vec!["r07", "r06", "r05", "r04", "r03", "r02", "r01", "r00"],
        );
        assert!(dirs.len() <= 8);
        assert!(
            !names.iter().any(|n| n == "abandoned" || n == "stray"),
            "no-trace dir and stray file excluded"
        );

        // A missing / empty service dir yields an empty vec.
        assert_eq!(
            recent_run_dirs(&ServiceRuns::kept(dir.path().join("absent")), 8),
            [] as [PathBuf; 0]
        );
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir empty");
        assert_eq!(
            recent_run_dirs(&ServiceRuns::kept(&empty), 8),
            [] as [PathBuf; 0]
        );
    }

    #[test]
    fn the_log_anchor_and_the_tree_select_the_same_real_dirs() {
        // Bug A's "can't drift again" contract. The tree folds `recent_run_dirs` (real dirs only)
        // and the log tail anchors on `.last()` of that *same* list — so they are structurally
        // unable to disagree about which dir is real. Over one disk mixing real and abandoned
        // dirs: the predicate classifies each, `recent_run_dirs` excludes the abandoned dir, and
        // its newest entry (the log anchor) is the newest *real* run — never the abandoned newest.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        let real_old = write_run(home.path(), "web", "260718-072331-m");
        let real_new = write_run(home.path(), "web", "260718-072617-822");
        let abandoned = write_abandoned_dir(home.path(), "web", "260718-072617");
        set_mtime(&real_old, 1_000);
        set_mtime(&real_new, 2_000);
        set_mtime(&abandoned, 3_000); // newest by mtime, yet trace-less

        // The predicate itself: a real dir is real, an abandoned dir is not.
        assert!(is_real_run_dir(&real_new));
        assert!(!is_real_run_dir(&abandoned));

        // The tree/log source excludes the abandoned dir and holds only real runs.
        let recent = recent_run_dirs(&ServiceRuns::kept(&base), 8);
        assert!(
            !recent.iter().any(|p| p == &abandoned),
            "recent_run_dirs excludes the abandoned dir",
        );
        assert!(
            recent.iter().all(|p| p.join(TRACE_FILE).is_file()),
            "every recent dir is a real run",
        );
        // The log anchor is the newest entry of that same list — the newest real run, never the
        // abandoned newest.
        assert_eq!(
            recent.last(),
            Some(&real_new),
            "the log anchors on the newest *real* run, not the abandoned newest",
        );

        // The daemon's activity seed reads the same run list's newest entry too, so the abandoned
        // dir is reported as activity on neither path.
        assert_eq!(
            newest_recorded_run_dir(&ServiceRuns::kept(&base)).as_ref(),
            Some(&real_new),
            "the activity seed anchors on the newest run, like the log",
        );
    }

    /// The run corpus at `base` in which each of `names` keeps every run, as `keep_runs
    /// Always` does.
    fn corpus(base: PathBuf, names: &[&str]) -> RunCorpus {
        RunCorpus {
            bases: RunBases::kept(base),
            keeps_every_run: names.iter().map(|name| (*name).to_owned()).collect(),
            tallies: HashMap::new(),
        }
    }

    /// Plants two kept failed bracketed runs for each of `services` under `scratch`.
    fn write_two_failed_runs(scratch: &Path, services: &[&str]) {
        for service in services {
            for (run, elapsed_ms) in [("261030-081502-m", 61_250), ("261030-091744-m", 4_020)] {
                write_bracketed_run(
                    scratch,
                    service,
                    run,
                    &crate::testutil::run_history_events(NodeStatus::Failed, elapsed_ms),
                    Some((RunVerdict::Failed, elapsed_ms)),
                );
            }
        }
    }

    #[test]
    fn a_service_lists_its_runs_off_both_bases_each_once() {
        // The kept base holds a failed run and one copied there whole, the live base that
        // copy's source and a run in flight. Every run lists once, newest first, the one in
        // flight with no verdict and the lane it waits on; the run in both is read from the
        // kept base. A kept copy with no trace yet is half copied, so the live dir stands in.
        use crate::testutil::{
            split_corpus, write_corpus_run, CORPUS_SEGMENT, SPLIT_COPIED_RUN, SPLIT_LANE,
            SPLIT_LIVE_ONLY, SPLIT_LIVE_RUN,
        };
        let (state, _temp, bases) = split_corpus();
        let service = bases.segment(CORPUS_SEGMENT);
        let listed = run_listing(&service, 10);
        let names: Vec<&str> = listed.iter().map(|entry| entry.run.as_str()).collect();
        assert_eq!(
            names,
            [
                SPLIT_LIVE_RUN,
                SPLIT_COPIED_RUN,
                "260905-074410-card-0uVBm0aV-1"
            ]
        );
        assert_eq!(listed[0].verdict, None);
        assert_eq!(listed[0].waiting.as_deref(), Some(SPLIT_LANE));
        assert_eq!(listed[1].verdict, Some((RunVerdict::Failed, 61_000)));
        let kept = bases.kept.clone().expect("a kept base");
        let live = bases.live.clone().expect("a live base");
        let dirs = recent_run_dirs(&service, 10);
        assert!(
            dirs.contains(&kept.join(CORPUS_SEGMENT).join(SPLIT_COPIED_RUN)),
            "{dirs:?}"
        );
        assert!(
            !dirs.contains(&live.join(CORPUS_SEGMENT).join(SPLIT_COPIED_RUN)),
            "{dirs:?}"
        );

        let half = "260905-111500-card-Up7Cr4Pl-1";
        write_corpus_run(
            live.parent().expect("the live home"),
            CORPUS_SEGMENT,
            half,
            &[open_ev(40, None, "./deploy.sh"), close_ev(40)],
            60,
        );
        write_corpus_run(state.path(), CORPUS_SEGMENT, half, &[], 60);
        let dirs = recent_run_dirs(&service, 10);
        assert!(
            dirs.contains(&live.join(CORPUS_SEGMENT).join(half)),
            "a half copy falls through to the live dir: {dirs:?}"
        );
        assert_eq!(run_listing(&service, 10).len(), 4);

        assert_eq!(
            service_segments(&bases),
            [CORPUS_SEGMENT, SPLIT_LIVE_ONLY],
            "the segments of both bases, each once"
        );
        assert_eq!(
            service_segments(&RunBases::kept(kept)),
            [CORPUS_SEGMENT],
            "the kept base alone has no run of the live-only service"
        );
    }

    /// The run history [`run_history_seed`] folds for `service` off `base`'s runs base — the
    /// whole-map call the daemon makes, narrowed to the one service under test, which keeps
    /// every run.
    fn history_of(base: &Path, service: &str) -> RunHistory {
        run_history_seed(
            &corpus(base.join(RUNS_LEAF), &[service]),
            &[service_state(service, 0)],
        )
        .get(service)
        .copied()
        .unwrap_or_default()
    }

    #[test]
    fn run_history_seed_skips_a_service_that_keeps_only_its_failures() {
        // A `keep_runs On_Fail` service keeps its failed runs and deletes its clean ones, so
        // its dirs are its failures, not its history: folded, a service that ran 200 times and
        // failed twice would boot as 2 runs and 2 failures. With no tally entry it gets no key,
        // and the wire reads zeros, as for a service that has not run. `keeper`, under
        // `keep_runs Always`, holds the very same two dirs and folds them, so the missing key
        // is the policy's and not an unreadable fixture's.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_two_failed_runs(scratch.path(), &["lunchbox.flaky", "keeper"]);
        let seed = [
            service_state("lunchbox.flaky", 0),
            service_state("keeper", 0),
        ];

        let history = run_history_seed(&corpus(scratch.path().join(RUNS_LEAF), &["keeper"]), &seed);
        assert!(
            !history.contains_key("lunchbox.flaky"),
            "an on_fail service's kept failures are not its run history: {history:?}",
        );
        assert_eq!(
            history.get("keeper"),
            Some(&RunHistory {
                runs_total: 2,
                run_failures_total: 2,
                run_time_total_ms: 61_250 + 4_020,
                ok_run_time_total_ms: 0,
            }),
            "a keep_runs Always service folds every dir it kept",
        );
    }

    #[test]
    fn run_history_seed_reads_the_tally_of_a_service_that_keeps_only_its_failures() {
        // `lunchbox.flaky` kept two failed runs of the 200 it made: its tally is its history,
        // read exactly, and its dirs are not folded on top.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_two_failed_runs(scratch.path(), &["lunchbox.flaky"]);
        let tally = RunHistory {
            runs_total: 200,
            run_failures_total: 2,
            run_time_total_ms: 9_000_000,
            ok_run_time_total_ms: 8_900_000,
        };
        let corpus = RunCorpus {
            tallies: HashMap::from([(
                "lunchbox.flaky".to_owned(),
                RunTally {
                    history: tally,
                    last_activity_ms: 1,
                },
            )]),
            ..corpus(scratch.path().join(RUNS_LEAF), &[])
        };

        let history = run_history_seed(&corpus, &[service_state("lunchbox.flaky", 0)]);
        assert_eq!(history.get("lunchbox.flaky"), Some(&tally));
    }

    #[test]
    fn run_history_seed_reads_a_service_that_keeps_every_run_off_its_dirs_alone() {
        // `keeper` keeps every run, so its two dirs are its history and its tally entry of 7
        // runs, recorded all the same, is not read: no run counts twice.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_two_failed_runs(scratch.path(), &["keeper"]);
        let corpus = RunCorpus {
            tallies: HashMap::from([(
                "keeper".to_owned(),
                RunTally {
                    history: RunHistory {
                        runs_total: 7,
                        ..RunHistory::default()
                    },
                    last_activity_ms: 1,
                },
            )]),
            ..corpus(scratch.path().join(RUNS_LEAF), &["keeper"])
        };

        let history = run_history_seed(&corpus, &[service_state("keeper", 0)]);
        assert_eq!(
            history.get("keeper"),
            Some(&RunHistory {
                runs_total: 2,
                run_failures_total: 2,
                run_time_total_ms: 61_250 + 4_020,
                ok_run_time_total_ms: 0,
            }),
        );
    }

    #[test]
    fn tallied_activity_age_dates_only_a_service_whose_dirs_are_not_its_history() {
        let stamped_90s_ago = RunTally {
            last_activity_ms: crate::status::now_ms() - 90_000,
            ..RunTally::default()
        };
        let corpus = RunCorpus {
            tallies: HashMap::from([
                ("lunchbox.flaky".to_owned(), stamped_90s_ago),
                ("keeper".to_owned(), stamped_90s_ago),
            ]),
            ..corpus(PathBuf::from("/nonexistent"), &["keeper"])
        };

        let age = corpus
            .tallied_activity_age("lunchbox.flaky")
            .expect("a tallied on_fail service has an age");
        assert!(
            (Duration::from_secs(90)..Duration::from_secs(100)).contains(&age),
            "{age:?}"
        );
        assert_eq!(corpus.tallied_activity_age("keeper"), None);
        assert_eq!(corpus.tallied_activity_age("デプロイ"), None);
    }

    #[test]
    fn run_history_seed_counts_a_parked_or_stopped_run_as_completed_and_not_failed() {
        // The live edge reports a parked run, and a stopped one, as `RunOk`, so the boot
        // seed reads their end records the same way: a run, its time in both totals, no
        // failure.
        let scratch = tempfile::tempdir().expect("tempdir");
        let service = "lunchbox.planner";
        write_bracketed_run(
            scratch.path(),
            service,
            "261030-081502-m",
            &crate::testutil::run_history_events(NodeStatus::Failed, 7_000),
            Some((RunVerdict::Parked, 7_100)),
        );
        write_bracketed_run(
            scratch.path(),
            service,
            "261030-091744-m",
            &crate::testutil::run_history_events(NodeStatus::Failed, 2_000),
            Some((RunVerdict::Failed, 2_100)),
        );
        write_bracketed_run(
            scratch.path(),
            service,
            "261030-101933-m",
            &crate::testutil::run_history_events(NodeStatus::Killed, 900),
            Some((RunVerdict::Stopped, 950)),
        );
        assert_eq!(
            history_of(scratch.path(), service),
            RunHistory {
                runs_total: 3,
                run_failures_total: 1,
                run_time_total_ms: 7_100 + 2_100 + 950,
                ok_run_time_total_ms: 7_100 + 950,
            },
        );
    }

    #[test]
    fn run_history_seed_totals_a_mixed_disk() {
        // One packaged service's disk carrying every shape at once, so its `pkg.name`
        // segment is read by the same call the daemon makes. A failed run raises the run
        // count, the fault count **and** the wall time — the service really did spend it —
        // but stays out of the total the average divides. A dir whose span nothing on disk
        // knows contributes **nothing at all**, not a zero-length run that would drag the
        // average toward zero: an in-progress run, a multi-root run whose second top-level
        // step is still open, a begun run with no end, and a lone `sandbox`/`worktree` scope
        // wrapper (what an **empty** `init`/`cleanup` persists on every reload).
        //
        // A **known limitation**, pinned so the next reader finds the choice instead of
        // re-deriving it: a *non-empty* `init`/`cleanup` body mints a run dir whose trace holds
        // work nodes — indistinguishable on disk from a run — and `is_run_node` says run. So
        // this seed counts it while the live `run_ok`/`run_failed` half never does. Accepted:
        // a disk discriminator is new on-disk state, and a shape heuristic would mis-sort a
        // one-step run, so the fold keeps **one** definition of a run across both readers.
        let scratch = tempfile::tempdir().expect("tempdir");
        let service = "lunchbox.develop";
        let failed_root = |elapsed_ms| TraceEvent::Closed {
            id: 2,
            status: NodeStatus::Failed,
            elapsed_ms,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        };
        let shapes: Vec<(Vec<TraceEvent>, Bracket)> = vec![
            (
                crate::testutil::run_history_events(NodeStatus::Ok, 240_000),
                None,
            ),
            (
                crate::testutil::run_history_events(NodeStatus::Failed, 60_000),
                None,
            ),
            (
                crate::testutil::run_history_events(NodeStatus::Killed, 900_000),
                None,
            ),
            (
                crate::testutil::run_history_events(NodeStatus::Skipped, 15),
                None,
            ),
            // An unsandboxed body's top-level steps: one run, their summed 60s, failed.
            (
                vec![
                    open_ev(1, None, "git fetch --all"),
                    close_ev(1),
                    open_ev(2, None, "./bin/digest --since \u{6628}\u{65e5}"),
                    failed_root(60_000),
                ],
                None,
            ),
            // Ended: its end's verdict and time, not its roots'.
            (
                crate::testutil::run_history_events(NodeStatus::Ok, 89_990),
                Some(Some((RunVerdict::Ok, 90_000))),
            ),
            (cmd_under_scope_events(NodeKind::Worktree), None),
            (in_progress_events(), None),
            (
                vec![
                    open_ev(1, None, "git fetch --all"),
                    close_ev(1),
                    open_ev(2, None, "cat wedge.fifo"),
                ],
                None,
            ),
            (vec![open_ev(1, None, "echo one"), close_ev(1)], Some(None)),
            (scope_wrapper_events(NodeKind::Sandbox), None),
            (scope_wrapper_events(NodeKind::Worktree), None),
        ];
        for (i, (events, bracket)) in shapes.into_iter().enumerate() {
            let run = format!("260819-0930{i:02}-card-70qVKLzs-{i}");
            match bracket {
                Some(ended) => write_bracketed_run(scratch.path(), service, &run, &events, ended),
                None => write_trace_run(scratch.path(), service, &run, &events),
            };
        }

        let history = history_of(scratch.path(), service);
        assert_eq!(
            history,
            RunHistory {
                runs_total: 7,
                run_failures_total: 3,
                run_time_total_ms: 240_000 + 60_000 + 900_000 + 15 + 60_000 + 90_000,
                ok_run_time_total_ms: 240_000 + 15 + 90_000,
            },
        );
        // The client derives the success rate as `(runs - failures) / runs` and the average
        // over `(runs - failures)`, so neither ratio may ever exceed one.
        assert!(history.run_failures_total <= history.runs_total);
        assert!(history.ok_run_time_total_ms <= history.run_time_total_ms);
    }

    #[test]
    fn run_verdict_reads_each_run_shape() {
        // A run dir's verdict and wall time. With its own records (`bracket` is `Some(end)`),
        // the end decides, whatever the roots say — the end is what the runner saw the body
        // return — and a begun run with no end has no verdict. A trace written before the
        // records existed (`bracket` is `None`) follows its roots: their summed time, and an
        // open root is unfinished. The roots' whole five-valued `NodeStatus` set maps as the
        // daemon reported the run: `Failed`/`Killed` fault (a `run_agent` deadline `CutShort`
        // still faults), `Ok`/`Skipped` proceeded (a false root guard closes `Skipped`) — the
        // agreement that keeps `failures` a subset of `runs` on both halves of the fold.
        let closed = |id: u64, status: NodeStatus, elapsed_ms: u64| TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        };
        let two_roots = |second: NodeStatus| {
            vec![
                open_ev(1, None, "git fetch --all"),
                closed(1, NodeStatus::Ok, 20_000),
                open_ev(2, None, "./bin/digest --since \u{6628}\u{65e5}"),
                closed(2, second, 40_000),
            ]
        };
        let mut rows: Vec<(&str, Vec<TraceEvent>, Bracket, _)> = vec![
            // An unsandboxed body between two top-level steps — its first root closed ok, the
            // second not opened yet. Every root on disk is closed, but the run has begun and not
            // ended.
            (
                "begun, no end",
                vec![open_ev(1, None, "echo 'a — 部署 🚀'"), close_ev(1)],
                Some(None),
                None,
            ),
            // A `fail(…)` after two good steps: failed, though no root closed failed.
            (
                "ended failed over ok roots",
                two_roots(NodeStatus::Ok),
                Some(Some((RunVerdict::Failed, 75_000))),
                Some((RunVerdict::Failed, 75_000)),
            ),
            // The end's wall time, not the roots' sum: untraced work between steps counts.
            (
                "ended ok, its own time",
                two_roots(NodeStatus::Ok),
                Some(Some((RunVerdict::Ok, 61_000))),
                Some((RunVerdict::Ok, 61_000)),
            ),
            // A parked run: its plugin parked the unit, whatever the roots say.
            (
                "ended parked over a failed root",
                two_roots(NodeStatus::Failed),
                Some(Some((RunVerdict::Parked, 62_000))),
                Some((RunVerdict::Parked, 62_000)),
            ),
            // A stopped run: a stop cut its wait for a lane, whatever the roots say.
            (
                "ended stopped over a killed root",
                two_roots(NodeStatus::Killed),
                Some(Some((RunVerdict::Stopped, 3_000))),
                Some((RunVerdict::Stopped, 3_000)),
            ),
            // A root left open (a cancel the body returned through) still follows the end.
            (
                "ended over an open root",
                vec![open_ev(1, None, "sleep 30")],
                Some(Some((RunVerdict::Ok, 5_000))),
                Some((RunVerdict::Ok, 5_000)),
            ),
            (
                "unrecorded, any faulted root fails the summed run",
                two_roots(NodeStatus::Failed),
                None,
                Some((RunVerdict::Failed, 60_000)),
            ),
            (
                "unrecorded, an open second root",
                vec![
                    open_ev(1, None, "git fetch --all"),
                    close_ev(1),
                    open_ev(2, None, "cat wedge.fifo"),
                ],
                None,
                None,
            ),
        ];
        for (status, verdict) in [
            (NodeStatus::Ok, RunVerdict::Ok),
            (NodeStatus::Skipped, RunVerdict::Ok),
            (NodeStatus::Failed, RunVerdict::Failed),
            (NodeStatus::Killed, RunVerdict::Failed),
        ] {
            rows.push((
                "unrecorded, one root",
                crate::testutil::run_history_events(status, 45_000),
                None,
                Some((verdict, 45_000)),
            ));
        }
        for (label, events, bracket, want) in rows {
            let scratch = tempfile::tempdir().expect("tempdir");
            let run = "261020-061502-k";
            let dir = match bracket {
                Some(ended) => write_bracketed_run(scratch.path(), "loop", run, &events, ended),
                None => write_trace_run(scratch.path(), "loop", run, &events),
            };
            assert_eq!(run_verdict(&dir), want, "{label}: {events:?}");
            // An unfinished run still lists, as a run to `trace`.
            let listed = run_listing(
                &ServiceRuns::kept(scratch.path().join(RUNS_LEAF).join("loop")),
                10,
            );
            assert_eq!(listed.len(), 1, "{label}: {listed:?}");
            assert_eq!(listed[0].run, run, "{label}");
            assert_eq!(listed[0].verdict, want, "{label}");
            assert_eq!(listed[0].waiting, None, "{label}: no block waits");
        }
    }

    #[test]
    fn an_unended_runs_open_lane_wait_is_what_it_waits_on() {
        // A run whose `with queue` block waits lists the lane of its newest wait still open;
        // a wait closed, or a run ended, waits on nothing.
        let wait = |id: u64, lane: &str| open_kind_ev(id, None, NodeKind::QueueWait, lane);
        let rows = [
            (
                "waiting",
                vec![
                    open_ev(1, None, "./fetch.sh"),
                    close_ev(1),
                    wait(2, "ops.重い-heavy"),
                ],
                None,
                Some("ops.重い-heavy"),
            ),
            (
                "a second wait after the first was taken",
                vec![
                    wait(1, "ops.light"),
                    close_ev(1),
                    open_kind_ev(2, None, NodeKind::Queue, "ops.light"),
                    wait(3, "ops.重い-heavy"),
                ],
                None,
                Some("ops.重い-heavy"),
            ),
            (
                "the place taken",
                vec![
                    wait(1, "ops.heavy"),
                    close_ev(1),
                    open_ev(2, None, "./build.sh"),
                ],
                None,
                None,
            ),
            (
                "ended mid-wait",
                vec![wait(1, "ops.heavy")],
                Some((RunVerdict::Failed, 9_000)),
                None,
            ),
        ];
        for (label, events, ended, want) in rows {
            let scratch = tempfile::tempdir().expect("tempdir");
            write_bracketed_run(
                scratch.path(),
                "lun.blocker",
                "261028-101500-1",
                &events,
                ended,
            );
            let listed = run_listing(
                &ServiceRuns::kept(scratch.path().join(RUNS_LEAF).join("lun.blocker")),
                10,
            );
            assert_eq!(listed.len(), 1, "{label}: {listed:?}");
            assert_eq!(listed[0].waiting.as_deref(), want, "{label}");
            assert_eq!(listed[0].verdict, ended, "{label}");
        }
    }

    #[test]
    fn run_history_seed_is_best_effort_and_silent() {
        // Every degraded input yields **no key** — the wire then carries zeros and the page
        // reads its placeholders — and none of them faults or blocks a daemon start. No runs base
        // (`validate`/`doctor`, no home anchor), a runs base that does not exist, a service with
        // no dir of its own, a run dir whose `trace.jsonl` is garbage, and one whose trace stops
        // mid-record (the half-written shape a killed writer leaves).
        let scratch = tempfile::tempdir().expect("tempdir");
        let seed = [service_state("digest", 0), service_state("ghost", 0)];
        assert!(
            run_history_seed(
                &RunCorpus {
                    keeps_every_run: ["digest", "ghost"].map(str::to_owned).into(),
                    ..RunCorpus::default()
                },
                &seed
            )
            .is_empty(),
            "no runs base means no history at all",
        );
        assert!(
            run_history_seed(
                &corpus(scratch.path().join("nowhere"), &["digest", "ghost"]),
                &seed
            )
            .is_empty(),
            "a missing runs base yields no history, no fault",
        );

        let runs = scratch.path().join(RUNS_LEAF).join("digest");
        for (run, bytes) in [
            ("260819-1", "not json\n{\"ev\":\"opened\"\n"),
            (
                "260819-2",
                "{\"ev\":\"opened\",\"id\":1,\"kind\":\"cmd\",\"label\":\"./bin/dige",
            ),
        ] {
            std::fs::create_dir_all(runs.join(run)).expect("mkdir");
            std::fs::write(runs.join(run).join(TRACE_FILE), bytes).expect("write trace");
        }

        let history = run_history_seed(
            &corpus(scratch.path().join(RUNS_LEAF), &["digest", "ghost"]),
            &seed,
        );
        assert!(
            history.is_empty(),
            "an unreadable trace records no run and no key: {history:?}",
        );
    }
}
