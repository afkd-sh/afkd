//! The on-attach run backfill (ADR-0068/ADR-0063): a **local** `afkd top` client reads the
//! daemon's own persisted `<state dir>/runs/<service>/<run>/{trace.jsonl,run.log}` and folds each
//! service's persisted runs into its card's run tree, activity peek, and log view **before** live
//! events stream in.
//!
//! The daemon keeps no in-memory ring (ADR-0068 decision 5); the durable per-run files are
//! the only source, so a run that ran while no client watched is still recoverable. This is
//! a pure client-side disk read that **reuses the existing readers/folds**: the trace path is
//! [`tracefile::read_trace_events`] + [`DashboardModel::apply_trace`] (the same fold the live
//! `Frame::Trace` client runs), and the log path is [`logfile::tail_run_log`] +
//! [`DashboardModel::apply_log`] — no parallel tree/log logic.
//!
//! **The tree is backfilled for every service, busy or not** — a busy (mid-run) service's
//! in-progress run is the newest run dir and folds like any other, so a client attaching N
//! minutes into a run recovers the pre-attach subtree instead of a run tree that starts at
//! the attach instant. The disk-backfill and the live stream overlap on the `[register,
//! disk-read]` window (an event flushed to `trace.jsonl` before the fan-out is read from both
//! disk and the buffered live channel), but the per-node id fold is idempotent for that
//! overlap: `TraceTree::open` treats an identical same-id `Opened` as a no-op, so a replayed
//! node neither doubles nor wipes. The same fold also handles the daemon-restart re-mint: a
//! root whose id regresses below the frontier is a fresh allocator, and resets the stale tree.
//!
//! **The log tail is backfilled for every service too**, with the same overlap made safe by the
//! ring's own idempotent key: [`LogSeam`]. A busy service's backfill arms the seam with the tail
//! it just pushed, so the daemon's live replay of that same in-progress run's trailing lines
//! folds once, not twice — the log's analogue of the tree's same-id `Opened` no-op. A not-busy
//! service's `run.log` is final and can never re-stream, so its backfill arms nothing.
//!
//! **A TCP client has no filesystem path, so the daemon serves it the same read.** On a TCP
//! attach the host performs *this* module's tree read on its own disk — [`tree_backfill_window`],
//! the same bound and the same reader — and bursts the events as
//! `Frame::Backfill` ahead of the live stream, where the client folds them through the same
//! `TraceTree` (`host::served_backfill_lines`, ADR-0068 decision 5's remote amendment). Only
//! *who reads the file* differs between the two paths; the bound and the fold are shared code, so
//! a remote tree cannot silently diverge from a local one. The **log** half is served the same
//! way (ADR-0068 decision 5's remote *log* amendment): the host tails the newest served run's
//! `run.log`, sanitizes each line on its own read so the ring text is byte-identical to a local
//! fold, and bursts them as `Frame::BackfillLog` after the tree burst, before the live stream
//! (`host::served_backfill_lines`). The client folds each through the same ring path
//! (`DashboardModel::apply_served_log`) and, for a **busy** service, arms its [`LogSeam`] from the
//! served texts — the wire twin of this module's own push-then-arm — so the daemon's live replay
//! of the in-progress run's trailing lines folds once. A remote client's log pane therefore now
//! seeds the same scrollback a local one does.
//!
//! **The daemon's two boot seeds live here as well** — [`newest_recorded_run_dir`] (the
//! `Last Activity` anchor) and [`run_history_seed`] (the run counters the info view's
//! `Runs`/`Failures`/`Total run time`/`Avg run time` read, and which no client-session fold can
//! recover) — because both walk the *same* run dirs through the *same* readers and the *same*
//! one definition of a run ([`is_run_node`]). Keeping them beside the client-side window is
//! what stops the daemon and a local client drifting on which dirs count as runs.
//!
//! All I/O is best-effort: a missing home / runs dir / file yields nothing and never panics.
//! Only the default `<state dir>/runs` base is read (a custom `runs_dir` degrades silently to
//! "no runs found"), mirroring [`tracefile::resolve_target`]'s default-runs behaviour.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use afkd_engine::log::LogStream;
use afkd_engine::logtext::sanitize_log_line;
use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent};
use afkd_tui::{DashboardModel, LogLine, LOG_RING_CAPACITY, TRACE_TREE_CAPACITY};

use crate::logfile::{self, RUN_LOG_FILE};
use crate::paths::RUNS_LEAF;
use crate::proto::ServiceState;
use crate::tracefile::{self, RunSpan, TRACE_FILE};

/// The **tree** backfill's window for one service: the run-bearing run dirs it folds and their
/// concatenated events, both oldest→newest. One value because the walk reads each candidate's
/// `trace.jsonl` exactly **once** ([`tree_backfill_window`]) — the dirs alone would force a second
/// read — and because both consumers want both halves: the events to fold, and `dirs.last()` as
/// the **log** tail's anchor (the same newest real dir the tree ends on, never a second picker).
pub(crate) struct TreeBackfill {
    /// The run-bearing run dirs in the window, oldest→newest. Its last entry is the log anchor.
    pub(crate) dirs: Vec<PathBuf>,
    /// Every event of those dirs, concatenated in the same oldest→newest order.
    pub(crate) events: Vec<TraceEvent>,
}

/// One candidate run dir's trace, read once: its events plus the id facts the window walk votes on.
struct RunTrace {
    /// Every event the dir's `trace.jsonl` parsed to, in write order.
    events: Vec<TraceEvent>,
    /// The lowest / highest `Opened` id in the run.
    min_id: u64,
    max_id: u64,
    /// How many nodes the run contributes to the tree (its `Opened` count).
    nodes: usize,
}

/// The **tree** backfill window for one service, oldest→newest — the one seam **both** backfill
/// paths share (the local client's own disk read in [`backfill_latest_runs`] and the daemon's
/// TCP-served burst in `host::served_backfill_lines`), so a remote tree can never silently span a
/// different set of runs than a local one.
///
/// The contract (ADR-0068 decision 5, amended 2026-07-28) is that attaching yields the tree a
/// client connected since the generation began is holding. So the window is bounded by the tree's
/// **own** node capacity, [`TRACE_TREE_CAPACITY`], in whole runs — not by a dir count with no
/// counterpart in a connected client — and it stops at the newest daemon **generation**. Walking
/// the trace-bearing dirs newest→oldest ([`recent_run_dirs`], mtime order):
///
/// - a **runless** lifecycle dir (a lone `sandbox`/`worktree` scope wrapper, e.g. an empty
///   `init`/`cleanup` under `in_sandbox`) takes no slot, does not end the walk, and does not vote
///   on the generation boundary — so right after a reload, before the new generation has run
///   anything, the window is still the previous generation's runs and the peek shows the last
///   real work instead of going blank;
/// - the walk **stops before** a dir whose highest `Opened` id is at or above the lowest of the
///   oldest dir kept so far. Within one generation ids strictly increase in open order, so that
///   regression is a re-minted allocator (`TraceHandle::new`, on every daemon boot and cold
///   reload) — an older generation, whose nodes a connected client does not hold either;
/// - the walk **stops after** the dir that brings the kept nodes to [`TRACE_TREE_CAPACITY`].
///   Crossing the bound on that last dir rather than stopping short is deliberate: folding a
///   superset is harmless — `TraceTree`'s `evict_to_capacity` drops whole oldest roots until the
///   bound holds, landing on exactly the set a connected client retains — while stopping short
///   would show *fewer* runs than one.
///
/// The generation stop is an **optimisation, not the correctness boundary**: `TraceTree::open`'s
/// generation guard already discards a stale generation on the fold side, so being conservative
/// here is free (anything ambiguous truncates the window and costs at most history the fold would
/// have dropped anyway). Its job is to not read, ship and fold events the fold would immediately
/// wipe. That is also the answer to the one order the walk cannot trust: two run dirs with
/// **exactly** equal mtimes fall back on [`recent_run_dirs`]'s name tiebreak, which the run
/// grammar's `-<ms>` conflict segment inverts, and an inverted pair is indistinguishable from a
/// re-mint (an older generation's ids also sit wholly above the newer one's) — so the walk stops
/// there and shows a shorter history rather than mixing generations. A real dir mtime is
/// sub-second, so a same-*second* conflict pair still orders correctly and never reaches the
/// tiebreak. Best-effort: a missing service dir yields nothing; a missing / truncated / garbage
/// trace records no run and contributes nothing.
pub(crate) fn tree_backfill_window(service_runs: &Path) -> TreeBackfill {
    let mut kept: Vec<(PathBuf, Vec<TraceEvent>)> = Vec::new();
    // The lowest `Opened` id over the dirs kept so far — the generation's retained floor.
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
        // `min_id <= max_id < oldest_min`, so the floor only ever descends.
        oldest_min = run.min_id;
        kept.push((dir, run.events));
        if nodes >= TRACE_TREE_CAPACITY {
            break;
        }
    }
    kept.reverse(); // oldest→newest, the order the fold rebuilds the live union in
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

/// Read one candidate run dir's `trace.jsonl` **once**, or `None` when it records no real
/// [run](is_run_node) — the per-dir step of [`tree_backfill_window`]'s walk. One read is the
/// point: the walk visits more dirs than the retired dir cap did, so classifying a dir and then
/// re-reading it to fold would double every candidate's I/O. Best-effort: a missing / truncated /
/// garbage trace parses to no run node and reads as no run.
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
            ran |= is_run_node(ev);
        }
    }
    ran.then_some(RunTrace {
        events,
        min_id,
        max_id,
        nodes,
    })
}

/// Fold each service's latest persisted run(s) into `model` from the daemon's
/// `<state dir>/runs` on disk (ADR-0068/0075) — the tree **and** the log tail for every
/// service, busy included. Called on the initial local attach and every local
/// reconnect, after `seed_from_snapshot` builds the empty cards and before the drive loop
/// consumes any wire frame — so backfilled content precedes live content in both the tree
/// (lower ids first) and the ring (older stamps first). `state` is afkd's state directory,
/// `None` when no anchor is set at all, which backfills nothing.
pub(crate) fn backfill_latest_runs(
    model: &mut DashboardModel,
    services: &[ServiceState],
    state: Option<&Path>,
) {
    let Some(state) = state else {
        return;
    };
    let runs_base = state.join(RUNS_LEAF);
    for svc in services {
        let busy = svc.busy_ms != 0;
        // The wire name stays qualified (`ns::name`); only the lookup path is encoded, so the
        // reader lands on the exact dir `scratch_root` writes (`afkd_lang::name_segment`).
        let service_runs = runs_base.join(afkd_lang::name_segment(&svc.name));
        // Trace → the run tree (which feeds the activity peek transitively), reusing the
        // offline reader and the live fold — for **every** service, busy included. A busy
        // service's in-progress run dir is the newest, so a client attaching mid-run
        // recovers its pre-attach subtree; the disk↔live overlap is made safe by the
        // idempotent id fold in `TraceTree::open` (an identical replayed `Opened` is a
        // no-op). Fold the window's dirs **oldest→newest** so the client rebuilds the same
        // per-service union the live stream did: the init lifecycle (id 1) and each run
        // (ids 2, 3, …) live in separate run dirs, and chronological folding lets a newer
        // generation's first root clear the prior generation via `TraceTree::open`'s
        // generation guard — no disk-side generation bookkeeping.
        let window = tree_backfill_window(&service_runs);
        for event in window.events {
            model.apply_trace(&svc.name, event);
        }
        // Log → the scrollback ring, reusing the tail reader and the live fold. The newest
        // **real** run only — the last of the oldest→newest real-run list the tree just folded,
        // *not* a separate picker. Deriving the log anchor from the same trace-filtered list the
        // tree uses is what makes them structurally unable to disagree about which dir is real:
        // an abandoned trace-less dir (a minted-but-never-written arming/forced-run dir, newest
        // by mtime) is already excluded, so the log never anchors on an empty dir and renders
        // nothing while the tree shows the real run (Bug A). Latest run only (the tree's
        // multi-run union is a tree concern; the log stays "what just happened"), for **every**
        // service, busy included: a client attaching mid-run must see the scrollback that already
        // exists on disk, not an empty pane that only fills if the in-flight step happens to speak
        // again. The overlap a busy service's live tail then replays is made safe by the ring's own
        // idempotent key — the `LogSeam` armed below. The stamp is split off for correct time
        // rendering; the `[service]`/narration tag stays as the persisted transcript wrote it
        // (re-running it through the live sink would re-time / re-stamp it), but the text *is*
        // passed through the live path's `sanitize_log_line` so one source line yields
        // byte-identical ring text on both paths — which is what lets the seam key on content.
        if let Some(run_dir) = window.dirs.last() {
            let tail = logfile::tail_run_log(&run_dir.join(RUN_LOG_FILE), LOG_RING_CAPACITY);
            let mut texts = Vec::with_capacity(tail.len());
            for (stamp, line) in tail {
                let line = sanitize_log_line(&line);
                texts.push(line.clone());
                model.apply_log(LogLine {
                    service: svc.name.clone(),
                    stream: LogStream::Stdout,
                    stamp,
                    line,
                    node: None,
                });
            }
            // Only a **busy** service's run can still re-stream, so only it arms the seam guard:
            // the not-busy path is unchanged, and a genuinely repeated line there is never
            // swallowed. Armed *after* the pushes, so the backfill never filters itself.
            if busy {
                model.arm_log_seam(&svc.name, texts);
            }
        }
        // Re-assert the list `Liveness` last-output anchor from the **wire**, overriding whatever
        // the replayed folds above left behind (ADR-0030) — else a just-attached client's
        // backfilled services could read `0s`. The daemon's `last_activity_ms` is the *only*
        // source on either transport: it is itself boot-seeded from these same run dirs
        // ([`host::boot_activity_seed`]), so a local client re-reading the disk here could only
        // add a second opinion — and the one it used to hold (the newest dir by mtime,
        // un-filtered) reported a minted-but-empty arming dir as activity. `Instant::now() − age`
        // re-anchors the wire's duration on the client's own monotonic clock — the *same*
        // expression `top::seed_from_snapshot` runs for a remote attach, so the two paths cannot
        // disagree by construction. A wire `None` — a service with no run on disk — is passed
        // through as a **blank**, not skipped: skipping it would leave the replayed folds' `now`
        // stamp and render `0s` for a service whose only run dir is this boot's still-empty
        // init run.
        model.seed_activity(
            &svc.name,
            svc.last_activity_ms
                .and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms))),
        );
    }
}

/// When a run last wrote output — the newest of the run dir's `run.log`/`trace.jsonl`
/// modification times (ADR-0030). A faithful proxy for "when did this service last emit", far
/// simpler than parsing the last log line's civil `StampTime` back to an epoch (no epoch helper
/// on `StampTime`, timezone-fiddly). Best-effort: `None` when neither file can be stat'd.
///
/// **Absolute**, not an age: the run listing ([`run_listing`]) puts this stamp on the wire, and a
/// client may never subtract its own clock from another host's (ADR-0079 §2b). The same-machine
/// subtraction lives in [`recorded_activity_age`], whose one caller reads the daemon's own disk.
fn recorded_activity_at(run_dir: &Path) -> Option<SystemTime> {
    [RUN_LOG_FILE, TRACE_FILE]
        .iter()
        .filter_map(|f| std::fs::metadata(run_dir.join(f)).ok()?.modified().ok())
        .max()
}

/// The age of a run's **last written output** — `now` minus [`recorded_activity_at`].
/// Best-effort: `None` when neither file can be stat'd (the caller then seeds no anchor at
/// all). Same-machine `now − mtime`, safe because its one production caller — the daemon's boot
/// seed ([`host::boot_activity_seed`](crate::host)) — reads the daemon's own disk.
pub(crate) fn recorded_activity_age(run_dir: &Path) -> Option<Duration> {
    let mtime = recorded_activity_at(run_dir)?;
    // A clock skew that puts the file "in the future" saturates to ZERO (reads `0s`, honest
    // enough), never an error.
    Some(
        SystemTime::now()
            .duration_since(mtime)
            .unwrap_or(Duration::ZERO),
    )
}

/// Whether `path` is a **real** run dir: a directory holding a `trace.jsonl`. An abandoned
/// forced-run dir (minted, `run.log` only, never a trace) is **not**. [`recent_run_dirs`] filters
/// on this so a trace-less dir never takes a slot in the tree fold — and, because the log tail
/// anchors on the newest of *that same* real-run list (see [`backfill_latest_runs`]) rather than a
/// separate picker, the log can never anchor an empty dir the tree skipped and render nothing
/// (Bug A). Keyed on `is_file()` presence, not parseability — a truncated/garbage trace still
/// qualifies (the reader degrades to nothing); only a wholly trace-less dir is filtered.
fn is_real_run_dir(path: &Path) -> bool {
    path.is_dir() && path.join(TRACE_FILE).is_file()
}

/// Whether one trace event is a **run**'s: an `Opened` whose kind is neither a
/// [`Sandbox`](NodeKind::Sandbox) nor a [`Worktree`](NodeKind::Worktree) scope wrapper. The single
/// definition both run readers share — [`read_run_trace`]'s full scan (the window walk, which
/// needs every `Opened`'s id anyway) and [`records_a_run`]'s short-circuiting `.any` (the
/// activity seed, which wants only the yes/no) — so the window and the seed cannot drift on what
/// counts as a run.
fn is_run_node(ev: &TraceEvent) -> bool {
    matches!(
        ev,
        TraceEvent::Opened { node, .. }
            if !matches!(node.kind, NodeKind::Sandbox | NodeKind::Worktree)
    )
}

/// Whether `path` recorded a real **run**: a real run dir ([`is_real_run_dir`]) whose trace holds
/// at least one [run node](is_run_node). An empty `init`/`cleanup`-under-`in_sandbox`
/// lifecycle emits **only** the wrapper (`Start` re-runs `init` on every daemon reload, so a
/// sandboxed service persists a run-shaped run dir whose trace is a lone `sandbox` open/close),
/// so it reads as no run — where `is_real_run_dir` (presence of a trace) would wrongly count it.
/// A true `on_trigger` run, or a sandbox-less service's `guard`/`cmd`, carries a work node and
/// reads as a run. Layered on the cheap presence gate, not a replacement: `is_real_run_dir` still
/// excludes the trace-less abandoned arming dir before any trace is read. Bounded — the
/// `.any(..)` short-circuits on the first work node, and a runless lifecycle dir is 1-2 lines.
fn records_a_run(path: &Path) -> bool {
    is_real_run_dir(path)
        && tracefile::read_trace_events(&path.join(TRACE_FILE))
            .iter()
            .any(is_run_node)
}

/// A service's **recent** run sub-directories under `<state dir>/runs/<service>/`, ordered
/// oldest→newest by the dir's modification time and capped to the newest `n`. Keys on mtime
/// (tie-broken by name), *not* the run-id string: the run grammar's optional `-<ms>` conflict
/// segment sits *before* the kind suffix (`afkd_engine::run_id`), so within one second a
/// conflict name (`…-128-m`) sorts *before* the earlier natural name (`…-m`) — lexical order is
/// not chronological there. A dir with no readable `trace.jsonl` (an **abandoned**
/// empty run dir, minted but never written) is skipped so it never consumes one of the `n`
/// slots. Best-effort: a missing / unreadable service dir or entry yields fewer dirs, never a
/// fault. Only the newest `n` dirs' traces are ever read — a service with hundreds of
/// historical runs is not scanned into the fold (the readdir is cheap; the reads are bounded).
fn recent_run_dirs(service_runs: &Path, n: usize) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(service_runs) else {
        return Vec::new();
    };
    let mut dirs: Vec<(std::time::SystemTime, std::ffi::OsString, PathBuf)> = Vec::new();
    for entry in read.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        // Skip a dir with no readable `trace.jsonl` (and any stray file) so an abandoned empty
        // run dir never takes a slot from a real run.
        if !is_real_run_dir(&entry.path()) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        dirs.push((mtime, entry.file_name(), entry.path()));
    }
    dirs.sort_by(|(at, an, _), (bt, bn, _)| (at, an).cmp(&(bt, bn)));
    // Keep only the newest `n`, still in oldest→newest order.
    if dirs.len() > n {
        dirs.drain(0..dirs.len() - n);
    }
    dirs.into_iter().map(|(_, _, path)| path).collect()
}

/// The newest run sub-directory under a service's `<state dir>/runs/<service>/` that recorded a real
/// **run** ([`records_a_run`]), walking newest→older, or `None` when the dir is missing / holds
/// no run — the daemon's boot **activity seed** anchor
/// ([`host::boot_activity_seed`](crate::host)), whose [`recorded_activity_age`] it feeds. Shares
/// the tree fold's *one* definition of a run (`records_a_run`), so the seed and the tree agree
/// on which dirs count — the same "one bound, both paths" discipline [`tree_backfill_window`]
/// applies. Filtering matters here twice over: a just-armed service that has run nothing has only
/// its **abandoned** arming dir (minted, `run.log`-only, no `trace.jsonl`) — its arm instant is not
/// activity; and a sandboxed service reloaded by a restart persists a runless `init`/`cleanup`
/// lifecycle dir (a lone `sandbox` open/close), whose *reload* instant is likewise not activity.
/// Both made `Last Activity` collapse onto the daemon's reconcile. Walking uncapped newest→older
/// (not stopping where [`tree_backfill_window`] does) is deliberate: the last real run may sit
/// *before* the window's generation stop, or past its node bound, and the column must still
/// surface it — blank only when **no** run survives on disk. Bounded: [`recent_run_dirs`] reads
/// no traces (it stats for `is_file`/mtime only), so `usize::MAX` costs the same readdir+sort; the
/// trace peeks happen only in the `find`, newest-first, stopping at the first run (normally the
/// 0th or 1st dir). Best-effort: an unreadable dir or entry is skipped, never a fault.
pub(crate) fn newest_recorded_run_dir(service_runs: &Path) -> Option<PathBuf> {
    recent_run_dirs(service_runs, usize::MAX)
        .into_iter()
        .rev()
        .find(|dir| records_a_run(dir))
}

/// One listed run: the dir's own name, when it last wrote, and its verdict — the per-row
/// payload [`run_listing`] hands `afkd runs` (`crate::runs`).
///
/// `at` and `verdict` are both optional and mean different things: an unstattable dir has no
/// `at` (nothing on disk says when), and a run that has not ended — a run in flight, or a
/// daemon that went away mid-run — has no `verdict` and still lists. Filtering the second out
/// would hide exactly the run an operator most wants to `trace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunEntry {
    /// The run dir's file name, the `<run>` half of a `<service>/<run>` `afkd trace` argument.
    pub(crate) run: String,
    /// When the run last wrote output ([`recorded_activity_at`]), absolute so it can cross a
    /// wire; `None` when neither of its files could be stat'd.
    pub(crate) at: Option<SystemTime>,
    /// `(succeeded, elapsed_ms)` from [`run_verdict`], `None` for a run that has not ended.
    pub(crate) verdict: Option<(bool, u64)>,
}

/// A service's newest `n` **run-bearing** run dirs, newest first — the whole reader behind
/// `afkd runs` (`crate::runs`), composed from the same three primitives the tree backfill, the
/// boot activity seed and the info view's counters run on ([`recent_run_dirs`],
/// [`records_a_run`], [`run_verdict`]). No parallel walk: `runs` and `trace` and the dashboard
/// cannot disagree about which dirs are runs, because there is one definition and it is here.
///
/// **Uncapped before the run filter, capped after**, exactly as [`newest_recorded_run_dir`] argues:
/// `recent_run_dirs(_, n)` caps on mtime *before* any trace is read, so a service with `n` newer
/// arming/lifecycle dirs would otherwise list nothing while its runs sit on disk. Uncapped costs
/// the same readdir+stat (that function reads no traces); the trace reads are bounded by the
/// `take(n)` plus whatever runless prefix sits above the newest run, and a runless dir is
/// 1-2 lines.
///
/// Best-effort throughout: a missing / unreadable service dir yields no entries, never a fault.
pub(crate) fn run_listing(service_runs: &Path, n: usize) -> Vec<RunEntry> {
    recent_run_dirs(service_runs, usize::MAX)
        .into_iter()
        .rev()
        .filter(|dir| records_a_run(dir))
        .take(n)
        .map(|dir| RunEntry {
            run: dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            at: recorded_activity_at(&dir),
            verdict: run_verdict(&dir),
        })
        .collect()
}

/// Which services have a run corpus: the directory entries directly under
/// `<state dir>/runs/`, name-sorted so a listing over the whole corpus is deterministic.
///
/// These are **on-disk segments** (`afkd.discuss.1`), not registry names: `name_segment` is
/// deliberately not reversible (`afkd_lang::namespace`), and this reader has no config to
/// consult anyway — which is what lets it name a pool copy no config lists. Best-effort: an
/// unreadable base yields nothing, and a stray file is not a service.
pub(crate) fn service_segments(runs_base: &Path) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(runs_base) else {
        return Vec::new();
    };
    let mut segments: Vec<String> = read
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    segments.sort();
    segments
}

/// One service's **run history** folded off its run dirs: the four counters the attach
/// snapshot carries (`proto::ServiceState::runs_total` and its three siblings) and the info
/// view derives `Runs`, `Failures`, `Total run time`, the success rate and `Avg run time`
/// from. Counters, never a pre-divided average, so the client keeps every figure live as
/// post-attach runs land on top.
///
/// `run_failures_total <= runs_total` and `ok_run_time_total_ms <= run_time_total_ms` hold by
/// construction (every run bumps the totals, then exactly one of the two verdict halves), so
/// the client's `(runs - failures)` derivations cannot underflow.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunHistory {
    /// Completed runs on record, both verdicts.
    pub(crate) runs_total: u64,
    /// How many of those faulted.
    pub(crate) run_failures_total: u64,
    /// Cumulative wall time of all completed runs.
    pub(crate) run_time_total_ms: u64,
    /// Cumulative wall time of the successful ones only.
    pub(crate) ok_run_time_total_ms: u64,
}

/// Fold each seeded service's **whole run history on disk** into a [`RunHistory`] — the
/// daemon's boot seed for the snapshot's run counters, the twin of
/// [`boot_activity_seed`](crate::host) beside which it is called (from `SocketHost::start`,
/// **before** `Inner` is built, so the I/O is structurally outside the registry lock the
/// log/trace fan-out takes). It answers "how long does a run of this service usually take"
/// on a client's *first* frame, for a daemon that has been up for seconds and a service that
/// has been running for days — a client-session fold cannot.
///
/// Read **once, here**: the live fold in `BroadcastReporter::emit_guarded` keeps the counters
/// current from this boot on, so a week-old daemon never re-walks tens of MB of traces because
/// someone pressed `i`. That is also why it cannot double count — `SocketHost::start` runs
/// before anything arms, so every dir walked here belongs to an earlier daemon generation.
///
/// Per service it walks [`recent_run_dirs`] uncapped (a readdir + stat, no trace read) and
/// reads each dir's trace **once** through the shared [`tracefile::read_trace_and_span`],
/// dropped per dir so peak memory is one trace. What counts as a run is
/// [`run_verdict`]: an ended one — a run still in flight at attach is not counted. The window is therefore "every run-shaped run dir still on disk" — run
/// pruning caps it, and deleting run dirs legitimately resets the statistic.
///
/// **A non-empty `init`/`cleanup` counts as a run here, and nowhere else.** A lifecycle body
/// goes through the same `context_for`/`install_trace` a run does (`system::run_body`), so it
/// mints a run dir whose trace holds work nodes and [`is_run_node`] says *run* — while the
/// live half never sees it (`supervisor::run_service_lifecycle` emits no `run_ok`/`run_failed`
/// edge), and nothing on disk names which body a run ran. Counting it is the deliberate cost of
/// keeping **one** definition of a run across both readers rather than forking a second: for a
/// service declaring a non-empty `init` — re-run on every daemon reload — those short runs land
/// in the seed's sample and pull `Avg run time` below the true run mean. A disk-side
/// discriminator would need new on-disk state; that is a follow-up, not a shim here.
///
/// Best-effort throughout, exactly like [`boot_activity_seed`](crate::host): no runs base (no
/// home anchor, `validate`/`doctor`, unit tests), no service dir, no readable trace ⇒ **no
/// key** ⇒ the wire carries zeros and the page reads its placeholders. Never a fault, never a
/// delayed bind. A config-relocated `runs_dir` reads as "no history", the same way it already
/// reads as "no runs found" for both backfill paths.
pub(crate) fn run_history_seed(
    runs_base: Option<&Path>,
    seed: &[ServiceState],
) -> HashMap<String, RunHistory> {
    let Some(runs_base) = runs_base else {
        return HashMap::new();
    };
    seed.iter()
        .filter_map(|s| {
            // The registry name stays qualified (`ns::name`); only the lookup path is encoded,
            // so this lands on the exact dir `scratch_root` wrote (`afkd_lang::name_segment`)
            // — the same derivation both backfill readers and the activity seed use.
            let service_runs = runs_base.join(afkd_lang::name_segment(&s.name));
            let mut history = RunHistory::default();
            for dir in recent_run_dirs(&service_runs, usize::MAX) {
                let Some((succeeded, elapsed_ms)) = run_verdict(&dir) else {
                    continue;
                };
                history.runs_total += 1;
                history.run_time_total_ms += elapsed_ms;
                if succeeded {
                    history.ok_run_time_total_ms += elapsed_ms;
                } else {
                    history.run_failures_total += 1;
                }
            }
            // A service that folded nothing gets no key at all (the activity seed's posture),
            // so the wire carries zeros rather than a fabricated "0 runs, 0ms" entry.
            (history.runs_total > 0).then(|| (s.name.clone(), history))
        })
        .collect()
}

/// One run dir's `(succeeded, elapsed_ms)` — its verdict and wall time — or `None` when the dir
/// records no countable run. The per-dir step of [`run_history_seed`]'s fold, reading the
/// trace exactly once.
///
/// `None` — contributing **nothing at all**, not a zero-length run — when the trace holds no
/// [run node](is_run_node): a lone `sandbox`/`worktree` lifecycle wrapper is not a run, on the
/// one definition both run readers share. Past that gate, the run's own records decide
/// ([`RunSpan`]):
/// - **Ended**: the verdict and wall time are the end record's. Its outcome maps as the live
///   `run_ok`/`run_failed` edge maps a run (`Proceed`/`Break` ok, `Fault` failed, both written
///   by the same runner), so the two halves of the fold — this seed and the live extension —
///   assign a run they *both* count the same verdict, `failures ⊆ runs` holds on both and the
///   success rate stays sound.
/// - **Begun**, with no end: `None`. The run is in flight, or its daemon went away mid-run. An
///   unsandboxed body opens one root per top-level step, so between two steps every root is
///   closed — only the end record says the run is over.
/// - **Unrecorded**, a trace written before the records existed: the roots rule below.
///
/// The roots rule reads a run's spine — its **parent-less** nodes, one for a sandboxed service,
/// one per top-level step for an unsandboxed body. The wall time is their summed `elapsed_ms`
/// (top-level steps run sequentially). `None` when it opened no root, or **any** opened root
/// never closed. The verdict follows the root closes: `Failed`/`Killed` ⇒ a failed run (both
/// come from a `Signal::Fault` — a `run_agent` deadline still faults), `Ok`/`Skipped` ⇒ a
/// successful one (a false root guard closes `Skipped` while the run proceeded, so the daemon
/// reported `run_ok` for it).
fn run_verdict(dir: &Path) -> Option<(bool, u64)> {
    let (events, span) = tracefile::read_trace_and_span(&dir.join(TRACE_FILE));
    if !events.iter().any(is_run_node) {
        return None;
    }
    match span {
        RunSpan::Ended { ok, elapsed_ms } => return Some((ok, elapsed_ms)),
        RunSpan::Begun => return None,
        RunSpan::Unrecorded => {}
    }
    let mut roots: Vec<(u64, Option<(NodeStatus, u64)>)> = Vec::new();
    for ev in &events {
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
        // `?`: one unclosed root and the whole run is uncountable — the general form of the
        // killed-mid-run rule, which also covers a partially-closed multi-root run.
        let (status, root_ms) = (*close)?;
        elapsed_ms += root_ms;
        succeeded &= !matches!(status, NodeStatus::Failed | NodeStatus::Killed);
    }
    Some((succeeded, elapsed_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_engine::log::JsonlTraceSink;
    use afkd_engine::logclock::StampTime;
    use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode, TraceSink};
    use afkd_tui::CardModel;

    /// A fixed civil stamp for the fixtures.
    fn stamp() -> StampTime {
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

    /// A single-card model whose one service is not-busy — the shape a cold local attach
    /// seeds before the backfill folds into it.
    fn model_with_card(service: &str) -> DashboardModel {
        let card = CardModel::seed(service.to_string(), "interval 1h", false);
        DashboardModel::seed("/sock", std::time::Instant::now(), vec![card])
    }

    /// A not-busy [`ServiceState`] for `service`.
    fn service_state(service: &str, busy_ms: u64) -> ServiceState {
        ServiceState {
            name: service.to_string(),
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
            queue_parallelism: None,
            orphan: false,
            stale: false,
            is_poller: false,
            tokens: 0,
            cost: 0.0,
            turns: 0,
            poisoned: false,
            next_ms: None,
            last_activity_ms: None,
            state_ms: None,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        }
    }

    /// Write a `trace.jsonl` for a `wf` root with one `cmd` child (both closed Ok) through the
    /// **real** `JsonlTraceSink` writer — so the round-trip proves the backfill reader equals
    /// the wire fold, and returns the run dir it wrote under.
    fn write_run(home: &Path, service: &str, run: &str) -> PathBuf {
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
    fn root_events(id: u64, kind: NodeKind, label: &str, status: NodeStatus) -> Vec<TraceEvent> {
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
    fn open_ev(id: u64, parent: Option<u64>, label: &str) -> TraceEvent {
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
    fn open_kind_ev(id: u64, parent: Option<u64>, kind: NodeKind, label: &str) -> TraceEvent {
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
    fn close_ev(id: u64) -> TraceEvent {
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

    /// One realistic **nested** run over the id range `first..=last`, the shape a sandboxed
    /// selfdev run persists: a `sandbox` scope root, a workflow under it, an agent under that,
    /// and every remaining id a tool leaf under the agent — the ancestor chain the card's peek
    /// renders. `gen` tags every label, so a fold can be searched for stragglers from the wrong
    /// generation; `live` leaves the whole chain open (a mid-run, the one the on-attach
    /// backfill must not decapitate). Ids are consecutive and ascending in open order, exactly
    /// as the per-service allocator mints them within one generation.
    fn nested_run_events(gen: char, first: u64, last: u64, live: bool) -> Vec<TraceEvent> {
        assert!(
            last >= first + 3,
            "a nested run needs a sandbox, a workflow, an agent and at least one leaf",
        );
        let tools = [
            "Bash rg -n \"fn seed_from_snapshot|reconnect\" crates/app/src/top.rs",
            "Read …/crates/app/src/top.rs",
            "Edit …/crates/tui/src/tracetree.rs 🚀 部署",
            "Bash cargo test -p afkd-app --lib backfill",
        ];
        let mut events = vec![
            open_kind_ev(
                first,
                None,
                NodeKind::Sandbox,
                &format!("gen{gen}::sandbox"),
            ),
            open_kind_ev(
                first + 1,
                Some(first),
                NodeKind::Workflow,
                &format!("gen{gen} wf afkd::discuss_task"),
            ),
            open_kind_ev(
                first + 2,
                Some(first + 1),
                NodeKind::Agent,
                &format!("gen{gen} afkd::discusser"),
            ),
        ];
        for id in first + 3..=last {
            let tool = tools[(id - first - 3) as usize % tools.len()];
            events.push(open_kind_ev(
                id,
                Some(first + 2),
                NodeKind::Tool,
                &format!("gen{gen} {tool}"),
            ));
        }
        if !live {
            events.extend((first..=last).rev().map(close_ev));
        }
        events
    }

    /// A lone scope-wrapper run: a closed `Opened`/`Closed` pair for a single node of `kind`
    /// (`Sandbox`/`Worktree`) with **no** child — the shape an **empty** `init`/`cleanup` under
    /// `in_sandbox` persists when a daemon reload re-arms the service (the reproduced runless
    /// lifecycle dir: the `in_sandbox` scope narrates enter/leave over an empty body).
    fn scope_wrapper_events(kind: NodeKind) -> Vec<TraceEvent> {
        root_events(1, kind, "lunchbox::sandbox", NodeStatus::Ok)
    }

    /// A scope wrapper of `kind` (id 1) enclosing one closed `Cmd` work node (id 2) — a
    /// **non-empty** sandboxed lifecycle, or a true `on_trigger` run under `in_sandbox`: it
    /// carries a work node, so it reads as a run.
    fn cmd_under_scope_events(kind: NodeKind) -> Vec<TraceEvent> {
        vec![
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind,
                    label: "lunchbox::sandbox".into(),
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
    fn in_progress_events() -> Vec<TraceEvent> {
        vec![
            open_ev(1, None, "wf"),
            open_ev(2, Some(1), "done-cmd"),
            close_ev(2),
            open_ev(3, Some(1), "cat wedge.fifo"),
        ]
    }

    /// Write `events` to a `trace.jsonl` under `home/runs/service/run` through the real
    /// `JsonlTraceSink` writer, returning the run dir. Unlike [`write_run`] the caller supplies
    /// the node shape, so a test can plant distinct per-generation init/run executes.
    fn write_trace_run(home: &Path, service: &str, run: &str, events: &[TraceEvent]) -> PathBuf {
        let (run_dir, sink) = trace_sink_at(home, service, run);
        for ev in events {
            sink.emit(ev.clone());
        }
        sink.clear();
        run_dir
    }

    /// [`write_trace_run`] with the run's own records, as the runner writes them: begun before
    /// `events`, and ended after them when `ended` is `Some((ok, elapsed_ms))` — `None` leaves
    /// a run that has not ended.
    fn write_bracketed_run(
        home: &Path,
        service: &str,
        run: &str,
        events: &[TraceEvent],
        ended: Option<(bool, u64)>,
    ) -> PathBuf {
        let (run_dir, sink) = trace_sink_at(home, service, run);
        sink.run_began();
        for ev in events {
            sink.emit(ev.clone());
        }
        if let Some((ok, elapsed_ms)) = ended {
            sink.run_ended(ok, elapsed_ms);
        }
        sink.clear();
        run_dir
    }

    /// Mint `home/runs/service/run` and a real `JsonlTraceSink` armed on its `trace.jsonl`.
    fn trace_sink_at(home: &Path, service: &str, run: &str) -> (PathBuf, JsonlTraceSink) {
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

    #[test]
    fn backfills_the_latest_run_tree_and_log() {
        // A not-busy service's latest run folds into its card's tree (via the real
        // writer's round-trip, proving the reader equals the wire fold) and its log ring.
        let home = tempfile::tempdir().expect("tempdir");
        write_run(home.path(), "web", "260714-093015");

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(card.trace.len(), 2, "wf root + one cmd child folded");
        assert_eq!(card.trace.roots(), &[1]);
        assert_eq!(card.trace.get(2).expect("child").label, "true");
        // The peek's data source is seeded.
        assert!(!card.trace.recent(5).is_empty());
        // The log ring holds both tailed lines, oldest→newest, tag intact.
        let lines: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(lines, vec!["[web] hello", "[web] bye"]);
    }

    #[test]
    fn backfilled_activity_is_recorded_time_not_zero() {
        // ADR-0030: after a client restart, a backfilled service's `Liveness` reads an
        // honest recorded-time age — not `0s` from the replayed folds. Two guards, per the
        // CLOCK_MONOTONIC hazard: (b) assert directly on `recorded_activity_age`'s computed
        // `Duration` (the reader the *daemon's* boot seed now runs over this same disk shape,
        // independent of the monotonic clock's boot slack), and (a) assert the rendered cell
        // reads a coarse minute-band token, not `0s`, driven off the wire value the daemon
        // derives from exactly that age.
        use afkd_lang::Keymap;
        use afkd_tui::{list_view, Keys};

        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_run(home.path(), "web", "260714-093015");
        // Stamp the run's files to ~90s in the past — a modest offset comfortably under any
        // runner's host uptime, so the seed math never underflows the monotonic clock.
        let now_epoch = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        set_mtime(&run_dir.join(RUN_LOG_FILE), now_epoch - 90);
        set_mtime(&run_dir.join(TRACE_FILE), now_epoch - 90);

        // Guard (b): the recorded age is ~90s, computed from the mtime — not ~0.
        let age = recorded_activity_age(&run_dir).expect("an age from the run's files");
        assert!(
            age >= Duration::from_secs(85),
            "the age is recorded-time-based (~90s), not now: {age:?}",
        );

        // The two-unit `format_elapsed` shows a seconds field (`1m 25s`…`1m 30s`), so match
        // the band + shape, not an exact string. A one-card top-level model puts the service
        // at row 0.
        let mut model = model_with_card("web");
        let svc = ServiceState {
            last_activity_ms: Some(age.as_millis() as u64),
            ..service_state("web", 0)
        };
        backfill_latest_runs(&mut model, &[svc], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert!(
            card.last_activity_at.is_some(),
            "the backfill seeded the activity anchor"
        );
        let keymap = Keymap::default();
        let v = list_view(&model, Instant::now(), Keys::from(&keymap));
        let cell = &v.rows[0].liveness;
        assert!(
            cell.starts_with("1m ") && cell.ends_with('s'),
            "the backfilled Liveness renders the recorded ~90s age, not 0s: {cell:?}",
        );
    }

    #[test]
    fn the_wire_idle_since_is_the_only_activity_source() {
        // The daemon's `last_activity_ms` is the **sole** source of the column, on
        // both transports — it is itself seeded from these run dirs, so the local client no
        // longer keeps a file-mtime opinion of its own. Two halves over one disk whose files
        // say ~90s:
        //   (a) the wire's ~10s wins outright — the rendered cell reads the seconds band, not
        //       the minute band the mtime would have produced;
        //   (b) a wire `None` over that same trace-bearing disk renders **blank**, not the
        //       mtime's ~90s and not the replayed folds' `0s`. That is the arm the deleted
        //       fallback got wrong: it reported a minted-but-empty arming
        //       dir's mtime as activity.
        use afkd_lang::Keymap;
        use afkd_tui::{list_view, Keys};

        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_run(home.path(), "web", "260714-093015");
        let now_epoch = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        set_mtime(&run_dir.join(RUN_LOG_FILE), now_epoch - 90);
        set_mtime(&run_dir.join(TRACE_FILE), now_epoch - 90);

        // (a) Wire present: the ~10s wire value is what renders. Distinguishable from the
        // ~90s mtime *and* comfortably under any runner's host uptime (no monotonic underflow,
        // unlike a large idle-since near boot).
        let mut model = model_with_card("web");
        let svc = ServiceState {
            last_activity_ms: Some(10_000),
            state_ms: None,
            ..service_state("web", 0)
        };
        backfill_latest_runs(&mut model, &[svc], Some(home.path()));
        let keymap = Keymap::default();
        let cell = &list_view(&model, Instant::now(), Keys::from(&keymap)).rows[0].liveness;
        assert!(
            cell.ends_with('s') && !cell.contains(' '),
            "the wire's ~10s idle-since renders as a lone seconds token, not the mtime's ~90s \
             minute band: {cell:?}",
        );

        // (b) Wire absent: blank, over a disk the tree half of the very same backfill just
        // folded — so this is not "nothing on disk", it is "the daemon says this service has
        // not run".
        let mut blank = model_with_card("web");
        backfill_latest_runs(&mut blank, &[service_state("web", 0)], Some(home.path()));
        assert!(
            !blank.cards[0].trace.is_empty(),
            "the fixture's disk really is foldable — the tree half read it",
        );
        assert!(
            blank.cards[0].last_activity_at.is_none(),
            "a wire `None` blanks the anchor rather than leaving the folds' `now`",
        );
        let cell = &list_view(&blank, Instant::now(), Keys::from(&keymap)).rows[0].liveness;
        assert_eq!(
            cell, "",
            "a blank wire activity renders blank over a trace-bearing disk, not 0s",
        );
    }

    #[test]
    fn a_never_run_service_leaves_activity_blank() {
        // A never-active service (no run dir on disk) is never seeded, so its anchor stays
        // `None` → the layout renders a blank `Liveness` cell (idle + no run). A **busy**
        // service with no trace on disk (ran but nothing persisted yet) likewise degrades
        // to empty without faulting.
        use afkd_lang::Keymap;
        use afkd_tui::{list_view, Keys};

        let home = tempfile::tempdir().expect("tempdir");
        // No runs written for "web" at all.
        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));
        assert!(
            model.cards[0].last_activity_at.is_none(),
            "a never-run service is never seeded"
        );
        let keymap = Keymap::default();
        let v = list_view(&model, Instant::now(), Keys::from(&keymap));
        assert_eq!(
            v.rows[0].liveness, "",
            "a never-active service renders blank"
        );

        // A never-run **busy** service (no trace.jsonl at all) still degrades to an empty
        // tree and an unseeded anchor — no fault.
        let mut busy = model_with_card("busy");
        backfill_latest_runs(&mut busy, &[service_state("busy", 4200)], Some(home.path()));
        assert!(
            busy.cards[0].trace.is_empty(),
            "a never-run busy service has an empty tree"
        );
        assert!(
            busy.cards[0].last_activity_at.is_none(),
            "a never-run busy service is never seeded"
        );
    }

    #[test]
    fn a_busy_service_backfills_its_in_progress_tree() {
        // The fix: a service running at attach (busy_ms != 0) now has its in-progress run
        // tree backfilled — a client attaching mid-run recovers the pre-attach nodes
        // instead of an empty (then post-attach-only) tree. The activity anchor is seeded
        // too (it now runs for busy services) — from the wire, which a busy service always
        // carries in production (its run's own output stamped the daemon's map).
        let home = tempfile::tempdir().expect("tempdir");
        write_trace_run(home.path(), "web", "260714-093015-m", &in_progress_events());

        let mut model = model_with_card("web");
        let svc = ServiceState {
            last_activity_ms: Some(3_000),
            ..service_state("web", 4200)
        };
        backfill_latest_runs(&mut model, &[svc], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(card.trace.len(), 3, "the whole in-progress tree is folded");
        assert_eq!(card.trace.roots(), &[1]);
        assert_eq!(card.trace.get(2).expect("closed child").label, "done-cmd");
        // The still-open node reads Running — a mid-run node, not reconciled away.
        let open = card.trace.get(3).expect("open child");
        assert_eq!(open.label, "cat wedge.fifo");
        assert_eq!(open.status, afkd_tui::tracetree::NodeStatus::Running);
        assert!(
            card.last_activity_at.is_some(),
            "the busy service's activity anchor is seeded"
        );
    }

    /// One physical `run.log` line as `StampingSink` writes it: the fixed 19-byte civil stamp,
    /// a space, then the raw text.
    fn stamped(text: &str) -> String {
        format!("260714 09:30:15.250 {text}\n")
    }

    /// An **adversarial** in-progress `run.log`: its raw (unsanitized) physical lines and the
    /// ring text each must fold to. Covers the classes a real mid-run transcript carries —
    /// a narration tag, an ANSI-SGR-coloured line, a wide/unicode path, a tab + an embedded
    /// `\r`, an empty line, a very long line — plus a final **unterminated** line (a run killed
    /// mid-write). The expected texts are derived from the same fixture, never hand-written.
    fn adversarial_log() -> (String, Vec<String>) {
        let raw = [
            "[web] cargo build --release".to_string(),
            "\u{1b}[31merror\u{1b}[0m: could not compile `afkd`".to_string(),
            "🚀 部署 /home/marisa/Projects/afkd/target/release/afkd".to_string(),
            "col1\tcol2\rcol3".to_string(),
            String::new(),
            format!("warning: unused variable `{}`", "x".repeat(400)),
        ];
        let mut body: String = raw.iter().map(|l| stamped(l)).collect();
        // A killed run's final partial line: stamped, but never newline-terminated.
        body.push_str(&stamped("[web] cat wedge.fifo").replace('\n', ""));
        let mut texts: Vec<String> = raw.iter().map(|l| sanitize_log_line(l)).collect();
        texts.push("[web] cat wedge.fifo".into());
        (body, texts)
    }

    #[test]
    fn a_busy_service_backfills_its_in_progress_log() {
        // A service running at attach now has its in-progress `run.log` folded
        // into the ring, so a client attaching mid-run sees the scrollback that already exists
        // on disk instead of an empty pane. The fixture is adversarial (escapes, wide unicode,
        // tab/embedded `\r`, empty, very long, unterminated), and the expectation is *derived*
        // from it through the live path's own `sanitize_log_line` — not hand-written.
        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_trace_run(home.path(), "web", "260714-093015-m", &in_progress_events());
        let (body, want) = adversarial_log();
        std::fs::write(run_dir.join(RUN_LOG_FILE), &body).expect("write log");

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 4200)], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(card.trace.len(), 3, "the busy tree is still seeded");
        let got: Vec<String> = card.log.iter().map(|e| e.text.clone()).collect();
        assert_eq!(
            got, want,
            "the busy log matches the on-disk tail, sanitized"
        );
        // The control bytes the live path strips never reach the ring on this path either.
        assert!(
            got.iter()
                .all(|t| !t.contains('\u{1b}') && !t.contains('\r') && !t.contains('\t')),
            "every backfilled line is printable-cell text: {got:?}",
        );
    }

    #[test]
    fn a_busy_log_backfill_then_live_overlap_is_idempotent() {
        // The live tail continues from the backfilled scrollback with no duplicate at the
        // seam. Backfill an in-progress `run.log`, then fold the last three of its lines again
        // **through the live path's shape** (a fresh `LogLine` with a *different* stamp and a
        // `node`, as the wire fold mints — so nothing but the text can match), then two
        // genuinely new lines. The ring must read exactly `tail ++ new`.
        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_trace_run(home.path(), "web", "260714-093015-m", &in_progress_events());
        let (body, tail) = adversarial_log();
        std::fs::write(run_dir.join(RUN_LOG_FILE), &body).expect("write log");

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 4200)], Some(home.path()));

        // The `[register, disk-read]` overlap: the daemon re-streams the tail's last three
        // lines, then the run speaks again.
        let live = |text: &str| LogLine {
            service: "web".into(),
            stream: LogStream::Stdout,
            stamp: StampTime {
                second: 59,
                millis: 999,
                ..stamp()
            },
            line: text.to_string(),
            node: Some(3),
        };
        let new = ["EOF on wedge.fifo".to_string(), "[web] done".to_string()];
        for text in tail[tail.len() - 3..].iter().chain(new.iter()) {
            model.apply_log(live(text));
        }

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        let got: Vec<String> = card.log.iter().map(|e| e.text.clone()).collect();
        let want: Vec<String> = tail.iter().chain(new.iter()).cloned().collect();
        assert_eq!(
            got, want,
            "the replayed overlap folded once — nothing doubled, nothing lost, order kept",
        );
    }

    #[test]
    fn a_quiet_busy_service_still_shows_its_pre_attach_log() {
        // A quiet in-flight step (a long poll producing no output) streams nothing after
        // attach, yet the pane is not empty — the pre-attach transcript is on the ring, and the
        // armed seam guard never eats it.
        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_trace_run(home.path(), "web", "260714-093015-m", &in_progress_events());
        let (body, want) = adversarial_log();
        std::fs::write(run_dir.join(RUN_LOG_FILE), &body).expect("write log");

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 4200)], Some(home.path()));
        // Not one live line folds — the run is parked.

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert!(!card.log.is_empty(), "the quiet busy pane is not empty");
        assert_eq!(
            card.log.iter().map(|e| e.text.clone()).collect::<Vec<_>>(),
            want,
        );
    }

    #[test]
    fn a_not_busy_service_arms_no_seam_guard() {
        // A not-busy service's `run.log` is final
        // and can never re-stream, so its backfill arms nothing — a live line whose text equals
        // a backfilled one is a *genuine* repeat and is admitted, never swallowed.
        let home = tempfile::tempdir().expect("tempdir");
        write_run(home.path(), "web", "260714-093015"); // hello / bye

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));
        model.apply_log(LogLine {
            service: "web".into(),
            stream: LogStream::Stdout,
            stamp: stamp(),
            line: "[web] hello".into(),
            node: None,
        });

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(
            card.log.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["[web] hello", "[web] bye", "[web] hello"],
            "the not-busy path arms no guard, so a genuine repeat survives",
        );
    }

    #[test]
    fn a_busy_backfill_then_live_overlap_is_idempotent() {
        // The unit-level guard for the double-fold the card's e2e test 2 names: the disk
        // backfill folds the in-progress tree, then the live stream replays the same
        // `Opened`s (the `[register, disk-read]` overlap window) and finally closes the
        // still-open node. No duplicate sibling appears, and the open node transitions to
        // closed **in place**.
        let home = tempfile::tempdir().expect("tempdir");
        write_trace_run(home.path(), "web", "260714-093015-m", &in_progress_events());

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 4200)], Some(home.path()));
        let before = model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .expect("card")
            .trace
            .len();
        assert_eq!(before, 3);

        // Live overlap: the same events stream in again, then the open node closes.
        for ev in in_progress_events() {
            model.apply_trace("web", ev);
        }
        model.apply_trace("web", close_ev(3));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(
            card.trace.len(),
            3,
            "the replayed overlap folds idempotently — no duplicate siblings"
        );
        assert_eq!(
            card.trace.get(1).expect("root").children,
            vec![2, 3],
            "the root keeps exactly its two children, not doubled"
        );
        assert_eq!(
            card.trace.get(3).expect("was-open child").status,
            afkd_tui::tracetree::NodeStatus::Ok,
            "the mid-run node closed in place, not as a new sibling"
        );
    }

    /// Stamp `dir`'s modification time (Linux `futimens` on the dir fd) so the mtime-ordered
    /// selection is deterministic without sleeping — the run grammar's optional `-<ms>` makes
    /// name order non-chronological, so [`recent_run_dirs`] keys on mtime instead.
    fn set_mtime(dir: &Path, secs_since_epoch: u64) {
        let f = std::fs::File::open(dir).expect("open dir");
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_since_epoch))
            .expect("set mtime");
    }

    #[test]
    fn newest_recorded_run_dir_picks_the_newest_run_dir() {
        // `newest_recorded_run_dir` walks the service's dirs
        // newest→older and returns the first that recorded a run — sharing the tree's own run
        // filter and the tree's own (mtime, name) order. So over a base holding several runs,
        // a stray file, and an abandoned trace-less dir that is the **newest** by mtime, it returns
        // exactly the newest *recorded* run — never the abandoned dir (reporting that dir's arm instant
        // as activity is bug B), and never the lexically-last name (the run grammar's `-<ms>`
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
            newest_recorded_run_dir(&base).as_ref(),
            Some(&conflict),
            "the newest run wins over the abandoned newest and the later name",
        );
        // The tree folds these same run dirs; its newest entry is the seed's pick — one
        // definition of "a real run" shared by both paths.
        assert_eq!(
            newest_recorded_run_dir(&base).as_ref(),
            tree_backfill_window(&base).dirs.last(),
            "the picker is the tree window's newest entry, not a second reader",
        );

        // Missing / empty / abandoned-only dirs yield None → the seed writes no key → blank.
        assert!(newest_recorded_run_dir(&home.path().join("absent")).is_none());
        let empty = home.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir empty");
        assert!(newest_recorded_run_dir(&empty).is_none());
        let arming = tempfile::tempdir().expect("tempdir");
        write_abandoned_dir(arming.path(), "fresh", "260716-120830");
        assert!(
            newest_recorded_run_dir(&arming.path().join(RUNS_LEAF).join("fresh")).is_none(),
            "a service whose only dir is a minted arming dir has no real run",
        );
    }

    #[test]
    fn records_a_run_needs_a_non_scope_node() {
        // A run dir whose trace holds only a scope wrapper — a lone
        // `sandbox` (the reproduced empty `init`/`cleanup` under `in_sandbox`) or a lone
        // `worktree` — is **not** a run; a `cmd` work node under that same wrapper **is**. A
        // trace-less dir (the abandoned arming dir) fails the cheap first gate before any read.
        let home = tempfile::tempdir().expect("tempdir");
        let sandbox = write_trace_run(
            home.path(),
            "lunchbox::digest",
            "260724-073949",
            &scope_wrapper_events(NodeKind::Sandbox),
        );
        let worktree = write_trace_run(
            home.path(),
            "lunchbox::digest",
            "260724-073950",
            &scope_wrapper_events(NodeKind::Worktree),
        );
        let cmd_under_sandbox = write_trace_run(
            home.path(),
            "lunchbox::digest",
            "260724-073951",
            &cmd_under_scope_events(NodeKind::Sandbox),
        );
        let abandoned = write_abandoned_dir(home.path(), "lunchbox::digest", "260724-073952");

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
    fn the_seed_falls_through_a_runless_lifecycle_to_the_last_run() {
        // A sandboxed service reloaded by a daemon restart persists a runless `init`/
        // `cleanup` lifecycle dir (a lone `sandbox` open/close), newer than its last real monthly
        // run. The seed must skip the reload dir and land on the run — never report the reload
        // instant as `Last Activity`. A plain (non-namespaced) service so the `::`→`.` dir
        // encoding — its own tested concern — never sits between the writer and the readers here.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("digest");
        let run = write_trace_run(
            home.path(),
            "digest",
            "260624-120000-m", // a month-old real monthly run
            &root_events(
                2,
                NodeKind::Cmd,
                "./bin/digest --since 昨日",
                NodeStatus::Ok,
            ),
        );
        let reload = write_trace_run(
            home.path(),
            "digest",
            "260724-073949", // the restart's empty in_sandbox lifecycle, newest
            &scope_wrapper_events(NodeKind::Sandbox),
        );
        set_mtime(&run, 1_000);
        set_mtime(&reload, 2_000); // the reload dir is the newest by mtime
        assert_eq!(
            newest_recorded_run_dir(&base).as_ref(),
            Some(&run),
            "the seed skips the reload lifecycle and anchors on the last real run",
        );

        // Uncapped reach: even behind ten reload lifecycles — more than the retired 8-dir cap —
        // the seed still finds the run (the column must not blank while a run survives on disk).
        for i in 0..10u64 {
            let d = write_trace_run(
                home.path(),
                "digest",
                &format!("260724-0740{i:02}"),
                &scope_wrapper_events(NodeKind::Sandbox),
            );
            set_mtime(&d, 3_000 + i);
        }
        assert_eq!(
            newest_recorded_run_dir(&base).as_ref(),
            Some(&run),
            "the uncapped walk finds a run buried under a pile of reload lifecycles",
        );

        // **And so does the tree.** A runless lifecycle dir takes no window slot, does not
        // end the walk and does not vote on the generation boundary, so right after a reload —
        // before the new generation has run anything — the window is still the previous
        // generation's last real run rather than empty. (Under the retired 8-dir cap this same
        // disk yielded nothing at all: eleven lifecycle dirs filled the window and the peek went
        // blank.) Deliberately a narrow exception to "the tree a connected client holds": that
        // client *was* wiped by the reload's own sandbox root, but blanking the peek after every
        // reload is worse than showing the last real work.
        let window = tree_backfill_window(&base);
        assert_eq!(
            window.dirs,
            vec![run.clone()],
            "the window falls through the lifecycle dirs to the last real run",
        );
        let mut model = model_with_card("digest");
        backfill_latest_runs(&mut model, &[service_state("digest", 0)], Some(home.path()));
        let card = model
            .cards
            .iter()
            .find(|c| c.name == "digest")
            .expect("card");
        assert_eq!(
            card.trace.roots(),
            &[2],
            "the peek's tree still holds the previous generation's run, not nothing",
        );
        assert_eq!(
            card.trace.get(2).expect("the run").label,
            "./bin/digest --since 昨日",
        );

        // A service whose **only** dir is a lone sandbox lifecycle → no run → blank on both.
        let only_reload = tempfile::tempdir().expect("tempdir");
        write_trace_run(
            only_reload.path(),
            "digest",
            "260724-073949",
            &scope_wrapper_events(NodeKind::Sandbox),
        );
        let only_base = only_reload.path().join(RUNS_LEAF).join("digest");
        assert!(
            newest_recorded_run_dir(&only_base).is_none(),
            "no run on disk → None → the seed writes no key → blank",
        );
        assert!(
            tree_backfill_window(&only_base).dirs.is_empty(),
            "and the tree window is empty — a lifecycle dir alone is not a run to show",
        );
    }

    #[test]
    fn the_seed_and_tree_agree_on_which_dirs_are_runs() {
        // Over one disk holding a runless sandbox lifecycle dir (newest) beside a real
        // run, both consumers exclude the *same* dir — the lifecycle takes no tree slot **and**
        // is not the seed's anchor. The cmd-under-sandbox counterpart, a genuine work node, still
        // does both. A plain (non-namespaced) service so the `::`→`.` dir encoding — its own
        // tested concern — never sits between the writer and the reader here.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("digest");
        let run = write_trace_run(
            home.path(),
            "digest",
            "260624-120000-m",
            &root_events(2, NodeKind::Cmd, "./bin/digest", NodeStatus::Ok),
        );
        let reload = write_trace_run(
            home.path(),
            "digest",
            "260724-073949",
            &scope_wrapper_events(NodeKind::Sandbox),
        );
        set_mtime(&run, 1_000);
        set_mtime(&reload, 2_000); // newest by mtime, yet runless

        // The tree folds only the run's node — the lifecycle dir took no slot.
        let mut model = model_with_card("digest");
        backfill_latest_runs(&mut model, &[service_state("digest", 0)], Some(home.path()));
        let card = model
            .cards
            .iter()
            .find(|c| c.name == "digest")
            .expect("card");
        assert_eq!(
            card.trace.roots(),
            &[2],
            "only the run's node is in the tree; the lifecycle dir contributed nothing",
        );
        // …and the seed anchors on that same run, not the reload — both exclude the reload dir.
        assert_eq!(
            newest_recorded_run_dir(&base).as_ref(),
            Some(&run),
            "the seed and the tree agree: the reload lifecycle dir counts for neither",
        );

        // The cmd-under-sandbox counterpart: a work node under the wrapper is a run, so it takes
        // a tree slot and is the seed's anchor.
        let cmd_home = tempfile::tempdir().expect("tempdir");
        let cmd_base = cmd_home.path().join(RUNS_LEAF).join("digest");
        let cmd_run = write_trace_run(
            cmd_home.path(),
            "digest",
            "260724-073949",
            &cmd_under_scope_events(NodeKind::Sandbox),
        );
        let mut cmd_model = model_with_card("digest");
        backfill_latest_runs(
            &mut cmd_model,
            &[service_state("digest", 0)],
            Some(cmd_home.path()),
        );
        let cmd_card = cmd_model
            .cards
            .iter()
            .find(|c| c.name == "digest")
            .expect("card");
        assert_eq!(
            cmd_card.trace.roots(),
            &[1],
            "the sandbox wrapper with a cmd child folds into the tree (a run)",
        );
        assert_eq!(
            newest_recorded_run_dir(&cmd_base).as_ref(),
            Some(&cmd_run),
            "and the seed anchors on it too — both count it",
        );
    }

    #[test]
    fn a_later_run_is_the_one_backfilled() {
        // Latest-run-only (the "what just happened" bound): two runs on disk, the newer one
        // (by mtime) is the one the log tail folds in — the log anchors on the newest of the
        // tree's run list, so the newer run wins.
        let home = tempfile::tempdir().expect("tempdir");
        let older = write_run(home.path(), "web", "260714-090000");
        let newer = write_trace_run(
            home.path(),
            "web",
            "260714-093015",
            // A genuine run (a `Cmd` root), so the run filter keeps it as the newer anchor — a
            // runless trace here would be filtered and the log would fall back to `older`.
            &root_events(2, NodeKind::Cmd, "newest-run", NodeStatus::Ok),
        );
        std::fs::write(
            newer.join(RUN_LOG_FILE),
            "260714 09:30:15.250 [web] newest-line\n",
        )
        .expect("write log");
        set_mtime(&older, 1_000);
        set_mtime(&newer, 2_000);

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        let lines: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            lines,
            vec!["[web] newest-line"],
            "only the latest run backfilled"
        );
    }

    #[test]
    fn no_home_and_no_runs_backfill_nothing_without_panic() {
        // A `None` home, a service with no runs dir, and a truncated trace all degrade
        // to nothing without panicking.
        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], None);
        assert!(model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .unwrap()
            .trace
            .is_empty());

        let home = tempfile::tempdir().expect("tempdir");
        // A service with a runs dir but a garbage trace / partial log still never panics.
        let run_dir = home
            .path()
            .join(RUNS_LEAF)
            .join("web")
            .join("260714-093015");
        std::fs::create_dir_all(&run_dir).expect("mkdir");
        std::fs::write(run_dir.join(TRACE_FILE), "!!! not json\n{\"ev\":\"opened\"")
            .expect("garbage trace");
        std::fs::write(run_dir.join(RUN_LOG_FILE), "260714 09:30:15.250 [web] tail")
            .expect("partial log");

        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));
        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        // The garbage trace parsed no complete node, so it confirms no run: the dir is excluded
        // from the run list, taking neither a tree slot nor the log anchor. A trace with no
        // confirmable run node contributes nothing on either surface (still no panic).
        assert!(card.trace.is_empty());
        assert!(
            card.log.is_empty(),
            "a runless garbage-trace dir anchors no log tail",
        );
    }

    #[test]
    fn two_generations_trim_to_newest() {
        // Four run dirs spanning two daemon generations — gen A: init
        // (id 1) + run (id 2); gen B: init (id 1) + run (id 2), each in its own dir with an
        // ascending mtime. The window walks newest→oldest and stops before `a_run`, whose max
        // id (2) is not below the floor `b_init` set (1) — an id regression, i.e. a re-mint — so
        // gen A is never read, shipped, or folded. The tree ends holding only gen B's two nodes,
        // with no disk-side generation bookkeeping. (The fold's own guard is the correctness
        // boundary and would trim gen A anyway; this walk just keeps it off the wire.)
        let home = tempfile::tempdir().expect("tempdir");
        let a_init = write_trace_run(
            home.path(),
            "web",
            "260716-000000-init",
            &root_events(1, NodeKind::Guard, "genA-init", NodeStatus::Skipped),
        );
        let a_run = write_trace_run(
            home.path(),
            "web",
            "260716-000100-run",
            &root_events(2, NodeKind::Cmd, "genA-run", NodeStatus::Ok),
        );
        let b_init = write_trace_run(
            home.path(),
            "web",
            "260716-010000-init",
            &root_events(1, NodeKind::Guard, "genB-init", NodeStatus::Skipped),
        );
        let b_run = write_trace_run(
            home.path(),
            "web",
            "260716-010100-run",
            &root_events(2, NodeKind::Cmd, "genB-run", NodeStatus::Ok),
        );
        set_mtime(&a_init, 1_000);
        set_mtime(&a_run, 2_000);
        set_mtime(&b_init, 3_000);
        set_mtime(&b_run, 4_000);

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(card.trace.len(), 2, "only gen B's two nodes remain");
        assert_eq!(card.trace.get(1).expect("id 1").label, "genB-init");
        assert_eq!(card.trace.get(2).expect("id 2").label, "genB-run");
    }

    #[test]
    fn the_real_two_generation_window_folds_the_newer_generation_intact() {
        // Over the id ranges of one service's `<state dir>/runs/afkd.discuss/`: gen A's window survivors are its **high** ids
        // (115..206 / 207..227 / 228..266 — its low-id dirs having aged out), then today's gen B
        // (2..53 / 54..119 / 120..131 / 132..169 / 170..204, the last still running). Each run is
        // the real nested shape (sandbox → workflow → agent → tool leaves), not a lone node, so
        // the decapitation this change fixes is visible at all: under the old 8-dir window gen B's
        // id 115 reopened gen A's id 115 **mid-run**, wiping 265 nodes together with the live
        // run's own ancestors and re-rooting every later event (nodes=90, roots=8).
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("afkd.discuss");
        let gen_a = [(115, 206), (207, 227), (228, 266)];
        let gen_b = [(2, 53), (54, 119), (120, 131), (132, 169), (170, 204)];

        let mut a_dirs = Vec::new();
        let mut all_events = Vec::new();
        for (i, (first, last)) in gen_a.into_iter().enumerate() {
            let events = nested_run_events('A', first, last, false);
            all_events.extend(events.clone());
            let dir = write_trace_run(
                home.path(),
                "afkd.discuss",
                &format!("260725-08581{i}-card-WOvS53gF-1"),
                &events,
            );
            set_mtime(&dir, 1_000 + i as u64);
            a_dirs.push(dir);
        }
        let live = gen_b.len() - 1;
        for (i, (first, last)) in gen_b.into_iter().enumerate() {
            let events = nested_run_events('B', first, last, i == live);
            all_events.extend(events.clone());
            let dir = write_trace_run(
                home.path(),
                "afkd.discuss",
                &format!("260726-07110{i}-card-0i36mqOA-1"),
                &events,
            );
            set_mtime(&dir, 2_000 + i as u64);
        }

        // The window: gen B's five dirs, oldest→newest, and not one of gen A's.
        let window = tree_backfill_window(&base);
        assert_eq!(window.dirs.len(), 5, "the window is gen B's five run dirs");
        assert!(
            !window.dirs.iter().any(|d| a_dirs.contains(d)),
            "the walk stopped before gen A: {:?}",
            window.dirs,
        );

        // Attaching on this disk: the whole run, not one without its head.
        let mut model = model_with_card("afkd::discuss");
        backfill_latest_runs(
            &mut model,
            &[service_state("afkd::discuss", 4200)],
            Some(home.path()),
        );
        let attached = model.cards[0].trace.clone();

        let mut folded = model_with_card("afkd::discuss");
        for ev in all_events {
            folded.apply_trace("afkd::discuss", ev);
        }
        let folded = folded.cards[0].trace.clone();

        for (label, trace) in [("attached", &attached), ("folded", &folded)] {
            assert_eq!(
                trace.len(),
                203,
                "{label}: gen B's five runs fold whole — 52+66+12+38+35 nodes",
            );
            assert_eq!(
                trace.roots().len(),
                5,
                "{label}: five roots, one per gen B run — not a root per orphaned leaf",
            );
            // No gen A node survived, by label: gen A's 115..206 range overlaps gen B's ids, so
            // only the label can tell the two generations' nodes apart.
            for &root in trace.roots() {
                assert!(
                    trace.get(root).expect("a root").label.starts_with("genB"),
                    "{label}: a gen A root lingers: {:?}",
                    trace.get(root).map(|n| n.label.clone()),
                );
            }
            // The decapitation signature: a wiped run's later events declare a parent the tree
            // no longer holds, so rule 2 re-roots them as parentless leaves. Every non-root node
            // here must resolve to a parent that really holds it as a child.
            for &root in trace.roots() {
                let mut stack = vec![root];
                let mut seen = 0usize;
                while let Some(id) = stack.pop() {
                    let node = trace.get(id).expect("a reachable node");
                    seen += 1;
                    for &child in &node.children {
                        assert_eq!(
                            trace.get(child).expect("a child").parent,
                            Some(id),
                            "{label}: node {child} does not point back at its parent",
                        );
                        stack.push(child);
                    }
                }
                assert!(seen >= 4, "{label}: root {root} kept its nested chain");
            }
            // The live run (ids 170..204) still has its ancestor path — sandbox → workflow →
            // agent → leaves — which is what the inline peek walks up from (`peek_container` is
            // `pub(crate)` in `afkd_tui`, so assert the chain it would find).
            let sandbox = trace.get(170).expect("the live run's sandbox root");
            assert_eq!(sandbox.parent, None);
            assert_eq!(sandbox.children, vec![171]);
            let workflow = trace.get(171).expect("the live workflow");
            assert_eq!(workflow.children, vec![172]);
            let agent = trace.get(172).expect("the live agent");
            assert_eq!(
                agent.children.len(),
                32,
                "{label}: the live agent kept every tool leaf",
            );
        }

        // Gen A's runs are out of the on-attach tree by design — a client that stayed
        // connected does not hold them either — but they are not lost: `afkd trace` reads them
        // back off the very dir the window skipped.
        let a_events = tracefile::read_trace_events(&a_dirs[0].join(TRACE_FILE));
        assert!(
            a_events.iter().any(|ev| matches!(
                ev,
                TraceEvent::Opened { node, .. } if node.label.starts_with("genA")
            )),
            "the skipped generation's trace still parses for `afkd trace`",
        );
    }

    #[test]
    fn a_generation_of_more_than_eight_run_dirs_folds_whole() {
        // The window is bounded by the tree's own node capacity, not by a dir count, so a
        // generation that has run more than the retired eight times backfills **all** of it —
        // the `o` run tree after a reconnect lists the runs a client that stayed lists, not the
        // newest eight.
        const RUN_COUNT: u64 = 12;
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        for i in 1..=RUN_COUNT {
            let dir = write_trace_run(
                home.path(),
                "web",
                &format!("260726-0730{i:02}-m"),
                &root_events(i, NodeKind::Cmd, &format!("run {i}"), NodeStatus::Ok),
            );
            set_mtime(&dir, 1_000 + i);
        }

        assert_eq!(
            tree_backfill_window(&base).dirs.len(),
            RUN_COUNT as usize,
            "every run dir of the generation is in the window",
        );

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));
        let card = &model.cards[0];
        assert_eq!(
            card.trace.roots(),
            (1..=RUN_COUNT).collect::<Vec<_>>(),
            "all twelve runs fold, oldest→newest",
        );
    }

    #[test]
    fn the_window_stops_when_the_kept_nodes_reach_the_tree_capacity() {
        // The walk stops **after** the dir that brings the kept nodes to
        // `TRACE_TREE_CAPACITY`. Crossing on that last dir rather than stopping short is
        // deliberate — folding a superset is harmless (the tree evicts whole oldest roots down
        // to the same set a connected client retains) while stopping short would show fewer runs
        // than one. Fourteen 200-node runs of one generation: ten cross the 2000-node bound.
        const PER_RUN: u64 = 200;
        const PLANTED: u64 = 14;
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        for i in 0..PLANTED {
            let first = i * PER_RUN + 1;
            let mut events = vec![open_ev(first, None, &format!("run {i}"))];
            events.extend((first + 1..first + PER_RUN).map(|id| {
                open_ev(
                    id,
                    Some(first),
                    "Bash cargo test -p afkd-app --lib backfill 🚀",
                )
            }));
            events.extend((first..first + PER_RUN).rev().map(close_ev));
            let dir = write_trace_run(home.path(), "web", &format!("260726-0730{i:02}-m"), &events);
            set_mtime(&dir, 1_000 + i);
        }

        let kept = TRACE_TREE_CAPACITY.div_ceil(PER_RUN as usize);
        let window = tree_backfill_window(&base);
        assert_eq!(
            window.dirs.len(),
            kept,
            "the walk keeps just enough dirs to cross the node bound",
        );
        // The crossing dir is included; the one older than it is not.
        let names: Vec<String> = window
            .dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.first().map(String::as_str), Some("260726-073004-m"));
        assert_eq!(names.last().map(String::as_str), Some("260726-073013-m"));

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));
        let card = &model.cards[0];
        assert_eq!(
            card.trace.len(),
            TRACE_TREE_CAPACITY,
            "the folded tree lands on the tree's own bound, whole runs",
        );
        assert_eq!(card.trace.roots().len(), kept, "ten whole runs retained");
    }

    #[test]
    fn non_overlapping_generations_trim_without_a_collision() {
        // Two generations whose retained id ranges do **not** overlap
        // produce no id collision at all, so nothing about a reused id can detect the boundary.
        // Gen A's window survivor is one high-id run (115..266); gen B's first run is 2..53.
        // The walk stops on the id *regression*, and the tree holds gen B only — otherwise gen
        // A's higher ids masquerade as the newest nodes and the peek anchors on yesterday's run.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        let a = write_trace_run(
            home.path(),
            "web",
            "260725-085816-m",
            &nested_run_events('A', 115, 266, false),
        );
        let b = write_trace_run(
            home.path(),
            "web",
            "260726-071130-m",
            &nested_run_events('B', 2, 53, false),
        );
        set_mtime(&a, 1_000);
        set_mtime(&b, 2_000);

        assert_eq!(
            tree_backfill_window(&base).dirs,
            vec![b],
            "the window stops before the older generation, with no collision to go on",
        );

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));
        let card = &model.cards[0];
        assert_eq!(card.trace.roots(), &[2], "gen B's root only");
        assert_eq!(
            card.trace.len(),
            52,
            "gen B's 52 nodes, none of gen A's 152"
        );
        assert!(
            card.trace.get(266).is_none(),
            "gen A's frontier is gone — the peek cannot anchor on it",
        );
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

        let dirs = recent_run_dirs(&base, 8);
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
        assert!(recent_run_dirs(&dir.path().join("absent"), 8).is_empty());
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir empty");
        assert!(recent_run_dirs(&empty, 8).is_empty());
    }

    /// Plant an **abandoned** forced-run dir: minted, a 0-byte `run.log`, no `trace.jsonl`.
    /// Returns the dir so the caller can stamp its mtime.
    fn write_abandoned_dir(home: &Path, service: &str, run: &str) -> PathBuf {
        let run_dir = home.join(RUNS_LEAF).join(service).join(run);
        std::fs::create_dir_all(&run_dir).expect("mkdir abandoned");
        std::fs::write(run_dir.join(RUN_LOG_FILE), b"").expect("empty run.log");
        run_dir
    }

    #[test]
    fn an_abandoned_newest_dir_never_masks_the_real_run() {
        // Bug A: a forced run leaves an abandoned dir (0-byte `run.log`, no `trace.jsonl`).
        // When it is the newest by mtime, the log tail must skip it — it anchors on the newest
        // of the tree's trace-filtered real-run list, not the raw newest dir — so the log reads
        // the older *real* run's content, not empty. Also the tree seeds the real run.
        let home = tempfile::tempdir().expect("tempdir");
        let real = write_run(home.path(), "web", "260718-072617-822"); // trace + hello/bye log
        let abandoned = write_abandoned_dir(home.path(), "web", "260718-072617"); // newest, empty
        set_mtime(&real, 1_000);
        set_mtime(&abandoned, 2_000); // abandoned is the newest by mtime

        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home.path()));

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        let lines: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            lines,
            vec!["[web] hello", "[web] bye"],
            "the abandoned newest dir was skipped; the real run's log seeded",
        );
        assert!(!card.trace.is_empty(), "the real run's tree seeded too");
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
        let recent = recent_run_dirs(&base, 8);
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
        // dir can no longer be reported as activity on either path.
        assert_eq!(
            newest_recorded_run_dir(&base).as_ref(),
            Some(&real_new),
            "the activity seed anchors on the newest run, like the log",
        );
    }

    #[test]
    fn a_fixed_disk_folds_to_a_byte_identical_peek_and_tree() {
        // Bug B's literal AC ("same disk state → same peek, every attach"). Seed a burst of
        // forced runs as distinct monotonic roots (ids 3,4,5,…), including a same-second `-<ms>`
        // conflict pair and a subset carrying the rare clone-path guard child, plus one
        // abandoned trace-less dir. Fold the *identical* disk into two fresh models and assert
        // the peek's recent-window projection and the roots are byte-identical — no read-dir
        // order sensitivity, and the abandoned dir never perturbs the fold.
        use afkd_tui::tracetree::NodeStatus as TreeStatus;

        // A forced run with a clone-path guard child: `not is_dir …/.git` skipped, then the cmd.
        let run_with_guard = |root: u64, child: u64, label: &str| -> Vec<TraceEvent> {
            vec![
                open_ev(root, None, label),
                TraceEvent::Opened {
                    node: TraceNode {
                        id: child,
                        parent: Some(root),
                        kind: NodeKind::Guard,
                        label: "not is_dir /tmp/clone/.git".into(),
                        detail: String::new(),
                    },
                    at: stamp(),
                },
                TraceEvent::Closed {
                    id: child,
                    status: NodeStatus::Skipped,
                    elapsed_ms: 0,
                    out: None,
                    cost: None,
                    turns: None,
                    tokens: None,
                },
                close_ev(root),
            ]
        };

        // Fold the fixed disk into a fresh model, returning the peek + roots projection.
        let fold = |home: &Path| -> (Vec<u64>, Vec<(u64, String, TreeStatus)>) {
            let mut model = model_with_card("web");
            backfill_latest_runs(&mut model, &[service_state("web", 0)], Some(home));
            let card = model.cards.iter().find(|c| c.name == "web").expect("card");
            let roots = card.trace.roots().to_vec();
            let recent = card
                .trace
                .recent(8)
                .iter()
                .map(|n| (n.id, n.label.clone(), n.status))
                .collect();
            (roots, recent)
        };

        // Build the identical burst under two independent homes.
        let build = |home: &Path| {
            // init (id 1) + a plain run (id 2).
            let init = write_trace_run(
                home,
                "web",
                "260718-072300-init",
                &root_events(1, NodeKind::Guard, "boot-init", NodeStatus::Skipped),
            );
            let f2 = write_trace_run(
                home,
                "web",
                "260718-072331-m",
                &root_events(2, NodeKind::Cmd, "run2", NodeStatus::Ok),
            );
            // A same-second `-<ms>` conflict pair: two forced runs whose *run ids* collide at
            // second resolution, so the later one carries the `-822-` conflict segment (which
            // sorts its name *before* the earlier natural one). ids 3+4 and 5.
            let f3 = write_trace_run(
                home,
                "web",
                "260718-072617-m",
                &run_with_guard(3, 4, "run3"),
            );
            let f4 = write_trace_run(
                home,
                "web",
                "260718-072617-822-m",
                &root_events(5, NodeKind::Cmd, "run4", NodeStatus::Ok),
            );
            let f5 = write_trace_run(
                home,
                "web",
                "260718-072659-m",
                &run_with_guard(6, 7, "run5"),
            );
            // An abandoned trace-less dir, newest of all — must never perturb the fold.
            let abandoned = write_abandoned_dir(home, "web", "260718-072700");
            // A fixed total order: (mtime, name). The conflict pair's mtimes are adjacent, not
            // equal — a real dir mtime is sub-second, so it orders a same-*name*-second pair
            // correctly and the name tiebreak never has to (it would invert them, since the
            // conflict segment sorts first).
            set_mtime(&init, 1_000);
            set_mtime(&f2, 2_000);
            set_mtime(&f3, 3_000);
            set_mtime(&f4, 3_001); // one tick after f3 — the same run-id second
            set_mtime(&f5, 4_000);
            set_mtime(&abandoned, 9_999);
        };

        let home_a = tempfile::tempdir().expect("tempdir a");
        let home_b = tempfile::tempdir().expect("tempdir b");
        build(home_a.path());
        build(home_b.path());

        let a = fold(home_a.path());
        let b = fold(home_b.path());
        assert_eq!(
            a, b,
            "same disk state folds to a byte-identical peek + tree"
        );
        // Sanity: the burst genuinely unioned (init + four distinct run roots), and the guard
        // children rode along — not a trivially-equal empty tree. Roots are in fold order, so
        // compare the *set*. Ids are the ones a real per-service allocator mints — strictly
        // increasing over the whole generation, children included — which is what the window
        // walk reads as "one generation": all five run dirs are kept, none stops the walk.
        let mut roots = a.0.clone();
        roots.sort_unstable();
        assert_eq!(roots, vec![1, 2, 3, 5, 6], "init + four distinct run roots");
        assert!(
            a.1.iter().any(|(_, label, _)| label.contains(".git")),
            "the clone-path guard child folded into the peek window",
        );
    }

    #[test]
    fn a_namespaced_service_backfills_from_the_encoded_dir() {
        // A namespaced service (`ns::name`, ADR-0072) keeps its qualified identity on the wire
        // but writes to the `.`-encoded dir, so the on-attach reader must look there. Plant the
        // real run under the **literal** `lunchbox.digest` (no re-derivation through the seam)
        // with an adversarial multi-line/unicode label, and a decoy under the legacy literal
        // `lunchbox::digest` — the migration decision says old dirs simply stop being read, so
        // nothing of the decoy may reach the card.
        let home = tempfile::tempdir().expect("tempdir");
        let run = "260721-171415-card-4uXsZDD0-1";
        let encoded = write_trace_run(
            home.path(),
            "lunchbox.digest",
            run,
            &root_events(
                1,
                NodeKind::Cmd,
                "cd /srv/lunchbox; \\\n    ./bin/digest --since 昨日 🚀",
                NodeStatus::Ok,
            ),
        );
        std::fs::write(
            encoded.join(RUN_LOG_FILE),
            "260721 17:14:15.250 [lunchbox::digest] digest ok — 12 rows\n",
        )
        .expect("write log");
        let decoy = write_trace_run(
            home.path(),
            "lunchbox::digest",
            "260720-090000-stale",
            &root_events(9, NodeKind::Cmd, "STALE-LEGACY-DIR", NodeStatus::Failed),
        );
        std::fs::write(
            decoy.join(RUN_LOG_FILE),
            "260720 09:00:00.000 [lunchbox::digest] STALE-LEGACY-LINE\n",
        )
        .expect("write decoy log");
        // The decoy is the newer dir by mtime, so a reader still pointed at `::` would prefer it.
        set_mtime(&encoded, 1_000);
        set_mtime(&decoy, 2_000);

        let mut model = model_with_card("lunchbox::digest");
        backfill_latest_runs(
            &mut model,
            &[service_state("lunchbox::digest", 0)],
            Some(home.path()),
        );

        let card = model
            .cards
            .iter()
            .find(|c| c.name == "lunchbox::digest")
            .expect("card");
        assert_eq!(card.trace.roots(), &[1], "the encoded dir's run folded");
        assert!(
            card.trace.get(1).expect("root").label.contains("昨日"),
            "the multi-line/unicode label survived the round-trip: {:?}",
            card.trace.get(1).expect("root").label,
        );
        let lines: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(lines, vec!["[lunchbox::digest] digest ok — 12 rows"]);
        // Nothing from the legacy `::` dir: it is orphaned, not read (no migration pass).
        assert!(
            card.trace.get(9).is_none(),
            "the legacy `::` dir's run is not folded",
        );
        assert!(
            !lines.iter().any(|l| l.contains("STALE-LEGACY")),
            "the legacy `::` dir's log is not tailed: {lines:?}",
        );
    }

    /// The run history [`run_history_seed`] folds for `service` off `base`'s runs base — the
    /// whole-map call the daemon makes, narrowed to the one service under test.
    fn history_of(base: &Path, service: &str) -> RunHistory {
        run_history_seed(Some(&base.join(RUNS_LEAF)), &[service_state(service, 0)])
            .get(service)
            .copied()
            .unwrap_or_default()
    }

    #[test]
    fn run_history_seed_counts_a_failed_run_outside_the_ok_total() {
        // A failed run raises the run count, the fault count **and** the
        // cumulative wall time — the service really did spend it running — but stays out of the
        // total the average divides. Realistic multi-minute runs, and a namespaced service so the
        // `::`->`.` encoding is exercised by the same call the daemon makes.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_trace_run(
            scratch.path(),
            "lunchbox.develop",
            "260819-093015-card-70qVKLzs-1",
            &crate::parity::run_history_events(NodeStatus::Ok, 90_000),
        );
        write_trace_run(
            scratch.path(),
            "lunchbox.develop",
            "260819-101500-card-70qVKLzs-2",
            &crate::parity::run_history_events(NodeStatus::Failed, 60_000),
        );

        let history = history_of(scratch.path(), "lunchbox::develop");
        assert_eq!(
            history,
            RunHistory {
                runs_total: 2,
                run_failures_total: 1,
                run_time_total_ms: 150_000,
                ok_run_time_total_ms: 90_000,
            },
        );
    }

    #[test]
    fn run_history_seed_maps_every_terminal_status_to_a_verdict() {
        // The verdict mapping, over the whole five-valued `NodeStatus` set the engine can close a
        // root with: `Failed`/`Killed` are the two faults (a `run_agent` deadline `CutShort`
        // still faults, so `Killed` is a failed run), while `Ok` and `Skipped` are runs the
        // daemon reported `run_ok` for — a false root guard closes `Skipped` and the run
        // proceeded. That agreement is what keeps `failures` a subset of `runs` on both halves of
        // the fold. `Running` never reaches disk as a close, so the unclosed-root case below
        // covers it instead.
        for (status, failed) in [
            (NodeStatus::Ok, false),
            (NodeStatus::Skipped, false),
            (NodeStatus::Failed, true),
            (NodeStatus::Killed, true),
        ] {
            let scratch = tempfile::tempdir().expect("tempdir");
            write_trace_run(
                scratch.path(),
                "digest",
                "260819-093015",
                &crate::parity::run_history_events(status, 45_000),
            );
            let history = history_of(scratch.path(), "digest");
            assert_eq!(history.runs_total, 1, "{status:?} is a completed run");
            assert_eq!(history.run_failures_total, u64::from(failed), "{status:?}");
            assert_eq!(history.run_time_total_ms, 45_000, "{status:?}");
            assert_eq!(
                history.ok_run_time_total_ms,
                if failed { 0 } else { 45_000 },
                "{status:?} feeds the average only when it is not a fault",
            );
        }
    }

    #[test]
    fn run_history_seed_skips_a_run_whose_root_never_closed() {
        // A daemon killed mid-run leaves an open root whose span nothing on disk
        // knows, so the dir contributes **nothing at all** — not a zero-length run that would
        // drag the average toward zero. Two shapes, both beside one good 90s run whose totals
        // must be all that remains: an in-progress single-root run, and a *multi-root* run whose
        // first top-level step closed and whose second is still open (the partially-closed case
        // the summed-roots rule needs).
        let scratch = tempfile::tempdir().expect("tempdir");
        write_trace_run(
            scratch.path(),
            "digest",
            "260819-093015",
            &crate::parity::run_history_events(NodeStatus::Ok, 90_000),
        );
        write_trace_run(
            scratch.path(),
            "digest",
            "260819-101500",
            &in_progress_events(),
        );
        write_trace_run(
            scratch.path(),
            "digest",
            "260819-110000",
            &[
                open_ev(1, None, "git fetch --all"),
                close_ev(1),
                open_ev(2, None, "cat wedge.fifo"), // a second top-level step, still running
            ],
        );

        assert_eq!(
            history_of(scratch.path(), "digest"),
            RunHistory {
                runs_total: 1,
                run_failures_total: 0,
                run_time_total_ms: 90_000,
                ok_run_time_total_ms: 90_000,
            },
            "only the one closed run counts; neither open-rooted dir moves a counter",
        );
    }

    #[test]
    fn run_history_seed_sums_every_root_of_a_multi_root_run() {
        // An unsandboxed service's top-level steps each open a parent-less node, so a run's wall
        // time is their sum (they run sequentially) and the run is failed if **any** of them
        // faulted — the general form of the single-root case a sandboxed service writes.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_trace_run(
            scratch.path(),
            "digest",
            "260819-093015",
            &[
                open_ev(1, None, "git fetch --all"),
                TraceEvent::Closed {
                    id: 1,
                    status: NodeStatus::Ok,
                    elapsed_ms: 20_000,
                    out: None,
                    cost: None,
                    turns: None,
                    tokens: None,
                },
                open_ev(2, None, "./bin/digest --since \u{6628}\u{65e5}"),
                TraceEvent::Closed {
                    id: 2,
                    status: NodeStatus::Failed,
                    elapsed_ms: 40_000,
                    out: None,
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            ],
        );

        assert_eq!(
            history_of(scratch.path(), "digest"),
            RunHistory {
                runs_total: 1,
                run_failures_total: 1,
                run_time_total_ms: 60_000,
                ok_run_time_total_ms: 0,
            },
            "one run of 60s that faulted — not two runs, and not 20s of ok time",
        );
    }

    #[test]
    fn a_begun_run_with_no_end_is_unfinished() {
        // Every root on disk is closed, but the run has begun and not ended, so it has no
        // verdict. It still lists, as a run to `trace`.
        let scratch = tempfile::tempdir().expect("tempdir");
        let dir = write_bracketed_run(
            scratch.path(),
            "loop",
            "261020-061502-k",
            &[open_ev(1, None, "echo 'a — 部署 🚀'"), close_ev(1)],
            None,
        );
        assert_eq!(run_verdict(&dir), None);
        let listed = run_listing(&scratch.path().join(RUNS_LEAF).join("loop"), 10);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].run, "261020-061502-k");
        assert_eq!(listed[0].verdict, None);
    }

    #[test]
    fn a_begun_and_ended_run_follows_its_end() {
        // An ended run's verdict and wall time are its end record's, whatever its roots say:
        // the end is what the runner saw the body return.
        let closed = |id: u64, status: NodeStatus, elapsed_ms: u64| TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        };
        let two_ok_roots = [
            open_ev(1, None, "git fetch --all"),
            closed(1, NodeStatus::Ok, 20_000),
            open_ev(2, None, "./bin/digest --since \u{6628}\u{65e5}"),
            closed(2, NodeStatus::Ok, 40_000),
        ];
        for (n, (events, ended)) in [
            // A `fail(…)` after two good steps: failed, though no root closed failed.
            (&two_ok_roots[..], (false, 75_000)),
            // The end's wall time, not the roots' sum: untraced work between steps counts.
            (&two_ok_roots[..], (true, 61_000)),
            // A root left open (a cancel the body returned through) still follows the end.
            (&[open_ev(1, None, "sleep 30")][..], (true, 5_000)),
        ]
        .into_iter()
        .enumerate()
        {
            let scratch = tempfile::tempdir().expect("tempdir");
            let dir = write_bracketed_run(
                scratch.path(),
                "digest",
                "260819-093015",
                events,
                Some(ended),
            );
            assert_eq!(run_verdict(&dir), Some(ended), "case {n}");
        }
    }

    #[test]
    fn a_trace_with_no_beginning_follows_the_roots() {
        // A run dir written before the run records keeps listing as it did: the roots rule,
        // their summed time, and an open root is unfinished.
        let scratch = tempfile::tempdir().expect("tempdir");
        let closed = |id: u64, status: NodeStatus, elapsed_ms: u64| TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        };
        let finished = write_trace_run(
            scratch.path(),
            "digest",
            "260819-093015",
            &[
                open_ev(1, None, "git fetch --all"),
                closed(1, NodeStatus::Ok, 20_000),
                open_ev(2, None, "./bin/digest"),
                closed(2, NodeStatus::Failed, 40_000),
            ],
        );
        assert_eq!(run_verdict(&finished), Some((false, 60_000)));
        let open = write_trace_run(
            scratch.path(),
            "digest",
            "260819-110000",
            &[
                open_ev(1, None, "git fetch --all"),
                close_ev(1),
                open_ev(2, None, "cat wedge.fifo"),
            ],
        );
        assert_eq!(run_verdict(&open), None);
    }

    #[test]
    fn run_history_seed_skips_a_begun_run_that_has_not_ended() {
        // A run in flight at attach — begun, its first root closed, no end yet — is not
        // counted, and the ended run beside it counts with its end's verdict and time.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_bracketed_run(
            scratch.path(),
            "digest",
            "260819-093015",
            &crate::parity::run_history_events(NodeStatus::Ok, 89_990),
            Some((true, 90_000)),
        );
        write_bracketed_run(
            scratch.path(),
            "digest",
            "260819-101500",
            &[open_ev(1, None, "echo one"), close_ev(1)],
            None,
        );
        assert_eq!(
            history_of(scratch.path(), "digest"),
            RunHistory {
                runs_total: 1,
                run_failures_total: 0,
                run_time_total_ms: 90_000,
                ok_run_time_total_ms: 90_000,
            },
        );
    }

    #[test]
    fn run_history_seed_skips_a_runless_lifecycle_dir() {
        // A lone `sandbox`/`worktree` scope wrapper — what an **empty**
        // `init`/`cleanup` persists on every daemon reload — is not a run, on the one
        // [`is_run_node`] definition both run readers share. Neither wrapper kind may move a
        // counter, and the neighbouring real run's totals must survive untouched.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_trace_run(
            scratch.path(),
            "digest",
            "260819-093015",
            &crate::parity::run_history_events(NodeStatus::Ok, 90_000),
        );
        for (run, kind) in [
            ("260819-101500", NodeKind::Sandbox),
            ("260819-101501", NodeKind::Worktree),
        ] {
            write_trace_run(scratch.path(), "digest", run, &scope_wrapper_events(kind));
        }

        assert_eq!(
            history_of(scratch.path(), "digest"),
            RunHistory {
                runs_total: 1,
                run_failures_total: 0,
                run_time_total_ms: 90_000,
                ok_run_time_total_ms: 90_000,
            },
            "a lifecycle wrapper is not a run — not even a zero-length one",
        );
    }

    #[test]
    fn run_history_seed_counts_a_lifecycle_body_as_a_run() {
        // A **known limitation**, pinned so the next reader finds the choice instead of
        // re-deriving it: a *non-empty* `init`/`cleanup` body runs through the same
        // `context_for`/`install_trace` a run does, so it mints a run dir whose trace holds work
        // nodes — indistinguishable on disk from a run (same run-id grammar, same node kinds,
        // no marker) — and `is_run_node` says run. So this seed counts it while the live
        // `run_ok`/`run_failed` half never does, and for a service declaring a short `init`
        // (re-run on every daemon reload) those runs pull `Avg run time` below the true run
        // mean.
        //
        // Accepted deliberately: the alternatives are worse inside this change's scope — a disk
        // discriminator is new on-disk state, and a shape heuristic would mis-sort a one-step
        // run — so the fold keeps **one** definition of a run across both readers. This test
        // documents that consequence rather than desiring it; a future discriminator flips it.
        let scratch = tempfile::tempdir().expect("tempdir");
        write_trace_run(
            scratch.path(),
            "digest",
            "260819-093015",
            &cmd_under_scope_events(NodeKind::Sandbox),
        );
        assert_eq!(
            history_of(scratch.path(), "digest").runs_total,
            1,
            "a non-empty lifecycle body reads as a run — the accepted cost of one shared \
             `is_run_node` definition",
        );
    }

    #[test]
    fn run_history_seed_holds_the_ratio_invariants_over_a_mixed_disk() {
        // The client derives the success rate as `(runs - failures) / runs`
        // and the average over `(runs - failures)`, so the seed must never produce a fault count
        // above the run count or an ok-time above the total. Asserted over one disk carrying
        // every shape at once — ok, failed, killed, skipped, mid-run, empty lifecycle wrapper,
        // non-empty lifecycle body — rather than a happy-path pair.
        let scratch = tempfile::tempdir().expect("tempdir");
        for (i, events) in [
            crate::parity::run_history_events(NodeStatus::Ok, 240_000),
            crate::parity::run_history_events(NodeStatus::Failed, 3_000),
            crate::parity::run_history_events(NodeStatus::Killed, 900_000),
            crate::parity::run_history_events(NodeStatus::Skipped, 15),
            in_progress_events(),
            scope_wrapper_events(NodeKind::Sandbox),
            cmd_under_scope_events(NodeKind::Worktree),
        ]
        .into_iter()
        .enumerate()
        {
            write_trace_run(
                scratch.path(),
                "digest",
                &format!("260819-0930{i:02}"),
                &events,
            );
        }

        let history = history_of(scratch.path(), "digest");
        assert!(
            history.run_failures_total <= history.runs_total,
            "the fault count cannot exceed the run count: {history:?}",
        );
        assert!(
            history.ok_run_time_total_ms <= history.run_time_total_ms,
            "the ok total cannot exceed the whole-history total: {history:?}",
        );
        // ...and the numbers themselves: four runs + the non-empty lifecycle body count; the
        // mid-run and the empty wrapper do not.
        assert_eq!(history.runs_total, 5);
        assert_eq!(
            history.run_failures_total, 2,
            "the failed and the killed run"
        );
        assert_eq!(history.run_time_total_ms, 1_143_015);
        assert_eq!(history.ok_run_time_total_ms, 240_015);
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
            run_history_seed(None, &seed).is_empty(),
            "no runs base means no history at all",
        );
        assert!(
            run_history_seed(Some(&scratch.path().join("nowhere")), &seed).is_empty(),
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

        let history = run_history_seed(Some(&scratch.path().join(RUNS_LEAF)), &seed);
        assert!(
            history.is_empty(),
            "an unreadable trace records no run and no key: {history:?}",
        );
    }
}
