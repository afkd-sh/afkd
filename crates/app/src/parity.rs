//! Surface-parity guardrails: when two code paths render or fold the *same* datum, they
//! must not drift. The drift has a typical shape — the service **peek** and the run
//! **tree** disagree on a label; the on-attach **backfill** drops a node the live stream
//! keeps — and it slips through whenever every surface is tested in isolation with a
//! single-line `foo`/`bar` fixture, so the tests encode the same blind spots as the code.
//!
//! This module holds parity assertions over **shared, adversarial** fixtures.
//! They assert the two surfaces read the *same* value, not two hand-written expected strings —
//! so a future change that reformats one surface without the other fails here.
//!
//! 1. [`peek_label_equals_tree_label_for_every_node`] — the tree row's [`node_line`] text and
//!    the [`PeekLine`] label (minus the kind glyph) are byte-identical for every node.
//! 2. [`backfilled_tree_equals_live_folded_tree`] — folding a run's events **live** and
//!    round-tripping the *same* events through the disk backfill reader yield structurally
//!    identical trees.
//! 3. [`multi_run_backfill_union_equals_live_union`] — a service's init + run live in
//!    *separate* run dirs, so the multi-run on-attach backfill must union them into the same
//!    tree the live stream built across those dirs; a single-latest-dir backfill would drop
//!    the init subtree on every restart.
//! 4. [`backfilled_log_text_equals_live_folded_log_text`] — the same source **bytes** fanned to
//!    the live capture and to the run's `run.log` must reach the ring as byte-identical text, so
//!    a mid-run attach's backfilled scrollback reads exactly as the live stream would have
//!    rendered it (and so the ring's content-keyed seam can match at all).
//! 5. [`remote_served_tree_equals_local_backfilled_tree`] — a **remote** client's run tree is
//!    built from the daemon's served `Frame::Backfill` burst rather than its own disk read, so
//!    the served read + the wire hop + the replay fold must land on the same tree the local
//!    backfill folds off shared disk; the two must not drift in bound, order, or content.
//! 6. [`remote_backfill_then_live_overlap_equals_live_only_tree`] — the served backfill and the
//!    live stream overlap on the `[register, read]` window, and live nodes that arrive after it
//!    are children of nodes only the backfill carried; both must fold as a purely-live client
//!    would (no doubled node, and no re-rooted orphan).
//! 7. [`namespaced_service_writes_and_reads_one_segment`] — the run-dir **writer**
//!    ([`crate::scratch_root`]'s composition) and the on-attach **reader**
//!    ([`backfill_latest_runs`]) derive a packaged service's path segment independently, so
//!    they must land on the same `pkg.name` directory over one shared fixture.
//! 8. [`a_stop_edge_drop_folds_like_a_reload_drop_on_both_surfaces`] — one service's card is
//!    pulled by two frames: a reload's `dropped` verdict and the out-of-band
//!    [`Meta::Dropped`](crate::proto::Meta::Dropped) an orphan's stop edge broadcasts. Same
//!    verdict, different trigger, so the two folds must leave the same card set and the same
//!    group rollups over one shared group fixture ([`orphan_group_snapshot`]).
//! 9. [`the_local_and_remote_activity_seeds_read_the_same_wire_value`] — `Last Activity` is one
//!    number the daemon produces (boot-seeded from its run dirs) and both transports consume:
//!    a remote client seeds from the snapshot alone, a local one runs that same seed and the
//!    disk backfill on top. The local path holds no second opinion: the newest run dir by
//!    mtime, un-filtered, would report an empty arming dir's mint time as activity, so the
//!    two would disagree by hours over one disk.
//! 10. [`remote_served_log_equals_local_backfilled_log`] — the log twin of criterion 5: a remote
//!     client seeds its scrollback from the daemon's served `run.log` tail (`Frame::BackfillLog`)
//!     rather than its own disk read, so the served read + the wire hop + the fold must reach the
//!     ring as byte-identical text to the local backfill, over one adversarial `run.log` written
//!     through the real `StampingSink`.
//! 11. [`reconnected_tree_equals_tree_connected_since_the_generation_began`] — the on-attach
//!     backfill's whole contract as an assertion: attaching at any instant must yield the tree a
//!     client connected since the generation began is holding. Over one fixture spanning a daemon
//!     **re-mint**, the disk window read back must equal the same events streamed live — which
//!     a recent-8-dir window and a collision-only generation trim would both fail, the latter by
//!     wiping the live run's own ancestors mid-fold.
//!
//! 12. *(none)* — the claude and codex session-key resolution is one function,
//!     [`afkd_engine::worker::WorkerTask::session_key`], so there is no second copy to compare.
//!
//! 13. [`a_pool_spawn_folds_like_a_reload_add_on_both_surfaces`] — the add twin of criterion 8:
//!     one service's card is *minted* by two frames, a reload's `added` verdict and the
//!     out-of-band [`Meta::Spawned`](crate::proto::Meta::Spawned) an `instances auto` pool
//!     broadcasts. Same verdict, different trigger, so the two folds must leave the same card
//!     set **in the same order** (the spliced pool order is what puts the copy beside its base)
//!     and the same group rollups, over the shared group fixture.
//!
//! 14. [`the_local_and_remote_run_history_seeds_read_the_same_wire_value`] — the run-history
//!     twin of criterion 9: `Runs`/`Failures`/`Total run time`/`Avg run time` are four numbers
//!     the daemon produces once (boot-seeded off its run dirs) and both transports consume
//!     from the snapshot alone. A local client additionally runs the disk backfill on top, so
//!     the two paths must land on the same four card counters over one disk — else the page
//!     would read one history locally and another remotely.
//!
//! 15. [`the_local_and_remote_status_reports_render_one_document_the_same_way`] — `afkd
//!     status` prints one report over two transports: the local snapshot file, and the same
//!     document served off another daemon's wire (ADR-0079 §2b). Both end at
//!     [`render_status`](crate::render_status), so the *only* difference the endpoint may
//!     make is the header's `afkd@<endpoint>:` prefix — every service line must be
//!     byte-identical over one shared document. Byte-identity is provable here and only
//!     here: two *live* reports move (`runs`, `run …` and `last … ago` all advance between
//!     two invocations), so the e2e asserts the remote report's columns by name instead.
//!
//! 16. [`console_tui_and_json_surfaces_neutralize_one_hostile_line_alike`] — one log line is
//!     rendered by three sibling surfaces: the headless console ([`StdioSink`]), the
//!     interactive ring (`ChannelLogSink`) and the structured stream (`JsonSink`, which also
//!     writes `daemon.log`). A line is not always afkd's own text — a forge trigger narrates a
//!     tracker title a stranger typed — so all three must neutralize it, and the two *render*
//!     surfaces must do so **identically**. A surface that did not would hand that stranger a
//!     write primitive on the operator's terminal.
//!
//! 17. [`the_reload_line_a_script_prints_equals_the_one_the_footer_flashes`] — one reload
//!     outcome is reported by two surfaces: the dashboard footer flashes
//!     [`Meta::Reloaded`](crate::proto::Meta::Reloaded)'s `message`, and the one-shot
//!     `afkd reload` prints it beside an exit code. The verb's whole promise is that a
//!     script reads the *same sentence* an operator watching `afkd top` reads, so the two
//!     are asserted equal off one shared frame ([`reload_fixture`]) rather than two
//!     hand-written strings — over the applied *and* the failed frame, since only the
//!     latter is the fault a build rejection produces.
//!
//! 18. Both must print one table, so the rows are folded once from one adversarial corpus
//!   ([`run_corpus`]) and rendered both ways — any field that fails to round-trip through the
//!   document, and any column the wire path spells differently, reddens here rather than in
//!   an e2e.
//!
//! 19. [`the_width_a_script_reads_equals_the_width_the_dashboard_folds`] — one
//!     [`Meta::QueueCapacity`](crate::proto::Meta::QueueCapacity) broadcast is read by
//!     two surfaces: `afkd queue NAME CAPACITY` composes its line from the frame, and every
//!     dashboard card on that lane re-stamps its own `queue_capacity` from it. The verb's
//!     promise is that a script reads the number the operator watching `afkd top` sees, so the
//!     two are folded off one shared frame ([`queue_lane_fixture`]) and the **numbers**
//!     compared — the wording is deliberately not pinned, since the footer's phrasing is the
//!     dashboard's own. The band row reads the same number. Its sibling,
//!     [`the_queue_reads_and_the_band_read_one_lane_table`], holds the two read surfaces of the
//!     snapshot's lane table to one set of lanes: `afkd queue` lists what the `Queues` band
//!     draws, at the same capacities, and the band's counts are the table's, not the badges'.
//!
//! 20. [`a_run_in_flight_reads_alike_off_the_live_base_on_both_transports`] — a run that keeps
//!     no dir of its own runs under the live base, and every run reader reads it there beside
//!     the kept corpus: the local `afkd top` and `afkd runs` off this host's disk, the remote
//!     ones off the daemon's. One corpus split across both bases ([`split_corpus`]) is folded
//!     and listed both ways, a run in both bases (a failed run mid-copy) read once.
//!
//! The fixture ([`parity_events`]) is deliberately realistic/adversarial (multi-line and
//! unicode/long labels, an empty and a rich detail, a guard/zero-output node, an open and a
//! closed-with-cost node) — the inputs that actually break things. It lives in `app` because
//! that is where the local `afkd top` client (the real consumer of both surfaces) lives, and
//! because the backfill reader is `pub(crate)`; consolidating both assertions plus the fixture
//! in one module is the "one shared fixture, reused by both" contract.

use std::collections::{BTreeMap, HashSet};

use afkd_engine::log::{JsonlTraceSink, RUN_LOG_FILE, TRACE_FILE};
use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode, TraceSink};
use afkd_tui::tracetree::Node;
use afkd_tui::treeview::{flatten, kind_glyph, node_line, Connector, PeekLine};
use afkd_tui::{CardModel, DashboardModel, TraceTree};

use crate::backfill::{backfill_latest_runs, RunBases};
use crate::paths::RUNS_LEAF;
use crate::proto::{Frame, LaneState, Meta, ReloadOutcome, ServiceState};
use crate::tracefile::read_trace_events;
use crate::{ProbeFinding, ProbeOutcome, ReadinessReport};

/// A fixed civil stamp for the fixture. Year **2026** so the `trace.jsonl` round-trip
/// (`yy` on disk, reconstructed `2000 + yy`) restores the year exactly — the backfill
/// parity below compares whole [`Node`]s, and [`Node`] includes `at`.
pub(crate) fn stamp() -> StampTime {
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
pub(crate) fn opened(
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
pub(crate) fn closed(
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
/// `Opened`s first then the selected `Closed`s. It covers every class the earlier drifts hid
/// behind `foo`/`bar` fixtures:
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
pub(crate) fn parity_events() -> Vec<TraceEvent> {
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

/// Folds the fixture events into a fresh [`TraceTree`].
fn fold_tree(events: &[TraceEvent]) -> TraceTree {
    let mut tree = TraceTree::default();
    for ev in events {
        tree.apply(ev.clone());
    }
    tree
}

/// A DFS pre-order dump of every node in `tree` (from its roots, children in open order),
/// cloned. Two structurally-identical trees yield identical vectors, so a single
/// `assert_eq!` over these vectors compares id/parent/kind/label/detail/at/children/status/
/// out/cost/turns/tokens for the whole tree at once.
fn all_nodes(tree: &TraceTree) -> Vec<Node> {
    let mut out = Vec::new();
    let mut stack: Vec<u64> = tree.roots().iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        if let Some(node) = tree.get(id) {
            out.push(node.clone());
            stack.extend(node.children.iter().rev().copied());
        }
    }
    out
}

#[test]
fn peek_label_equals_tree_label_for_every_node() {
    // Criterion 1: the run tree's row label and the peek's label (minus its kind glyph) are the
    // *same* `node_line`, so they cannot drift. Compare the two real render outputs — the
    // `TreeRow.label` `flatten` emits and the `PeekLine.label` the peek builds — over every node
    // of the adversarial fixture (multi-line id2, unicode/long id3, rich-detail id4, …), not two
    // hand-written expected strings.
    let tree = fold_tree(&parity_events());

    // Force every container fully expanded, so `flatten` emits a row for every node (a
    // default-collapsed container would otherwise skip its subtree's rows).
    let overrides: BTreeMap<u64, bool> = all_nodes(&tree).iter().map(|n| (n.id, false)).collect();

    let rows = flatten(&tree, &overrides, None);
    let tree_labels: BTreeMap<u64, String> =
        rows.iter().map(|row| (row.id, row.label.clone())).collect();

    for node in all_nodes(&tree) {
        let tree_label = tree_labels
            .get(&node.id)
            .unwrap_or_else(|| panic!("node {} has no tree row", node.id));
        let peek = PeekLine::from_node_at(&node, Vec::new(), Connector::None);
        let glyph_prefix = format!("{} ", kind_glyph(node.kind));
        let peek_body = peek
            .label
            .strip_prefix(&glyph_prefix)
            .expect("peek label starts with its kind glyph");

        assert_eq!(
            tree_label, peek_body,
            "peek and tree must render the same label for node {} ({:?})",
            node.id, node.kind
        );
        // The shared datum is flattened to a single logical line on both surfaces.
        assert!(
            !tree_label.contains('\n'),
            "node {}'s shared label must be single-line",
            node.id
        );
        // Sanity: the row label *is* the shared `node_line` — a `flatten` that stopped
        // routing through `node_line` would trip this too.
        assert_eq!(
            tree_label,
            &node_line(&node),
            "row label is node_line(node)"
        );
    }

    // Not vacuously equal: the relabelled loop node (id8) reads its *live* pass counter on
    // both surfaces, not the `times 3` it opened with — so a surface that dropped the
    // overlay would fail the equality above rather than agree on a stale label.
    assert_eq!(
        tree_labels.get(&8).map(String::as_str),
        Some("times 2/3"),
        "the loop row shows the pass it settled on"
    );
}

/// Writes `events` to a `trace.jsonl` under `dir` through the **real** [`JsonlTraceSink`]
/// writer (one JSON line per event), then returns the file path. Mirrors `backfill::write_run`
/// so the round-trip exercises the same writer the daemon uses.
pub(crate) fn write_trace_jsonl(
    dir: &std::path::Path,
    events: &[TraceEvent],
) -> std::path::PathBuf {
    let path = dir.join(TRACE_FILE);
    let sink = JsonlTraceSink::new();
    let target = path.clone();
    sink.install(Box::new(move || {
        std::fs::File::create(&target)
            .ok()
            .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
    }));
    for ev in events {
        sink.emit(ev.clone());
    }
    sink.clear();
    path
}

/// Seeds a one-card [`DashboardModel`] for `service` — the shape a cold local attach builds
/// before folding events into it, exactly as the live client and the backfill both do.
fn seed_model(service: &str) -> DashboardModel {
    let card = CardModel::seed(service.to_owned(), "interval 1h", false);
    DashboardModel::seed("/sock", std::time::Instant::now(), vec![card])
}

/// The `trace` of the one card in `model`.
fn card_trace<'a>(model: &'a DashboardModel, service: &str) -> &'a TraceTree {
    &model
        .cards
        .iter()
        .find(|c| c.name == service)
        .expect("card")
        .trace
}

#[test]
fn backfilled_tree_equals_live_folded_tree() {
    // Criterion 2: the on-attach backfill replays a run's persisted `trace.jsonl` into the same
    // fold the live `Frame::Trace` client runs, so the two trees must be structurally identical.
    // Fold the fixture live, round-trip the *same* events through the real writer + the backfill
    // reader, and assert whole-tree equality. Because the fixture contains a guard/zero-output
    // node (id5), a green result *is* the proof that class survives the round-trip.
    let events = parity_events();

    // Live: fold each event straight through the model, as the wire client does.
    let mut live = seed_model("svc");
    for ev in &events {
        live.apply_trace("svc", ev.clone());
    }

    // Backfill: write the same events to disk, read them back, fold a second model.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_trace_jsonl(dir.path(), &events);
    let read_back = read_trace_events(&path);
    let mut backfill = seed_model("svc");
    for ev in read_back {
        backfill.apply_trace("svc", ev);
    }

    let live_tree = card_trace(&live, "svc");
    let backfill_tree = card_trace(&backfill, "svc");

    // Legible failures first, then the whole-tree structural equality.
    assert_eq!(
        live_tree.roots(),
        backfill_tree.roots(),
        "roots must match after the round-trip"
    );
    assert_eq!(
        live_tree.len(),
        backfill_tree.len(),
        "node count must match after the round-trip"
    );
    assert_eq!(
        all_nodes(live_tree),
        all_nodes(backfill_tree),
        "every node (id/parent/kind/label/detail/at/status/out/cost/…) survives the round-trip"
    );
}

/// The **init** run's events: a service's `init` body persists a single `Guard` root (id 1),
/// closed `Skipped` with **no output** — the `⊘ not is_dir …/.git` guard `afkd_selfupdate`
/// shows. Its own run dir; the run below is a *separate* one.
fn init_events() -> Vec<TraceEvent> {
    vec![
        opened(
            1,
            None,
            NodeKind::Guard,
            "not is_dir /home/marisa/Projects/afkd/.git",
            "",
        ),
        closed(1, NodeStatus::Skipped, 0, None, None, None, None),
    ]
}

/// The trigger **run**'s events: the trigger body persists a single `Cmd` root (id 2), closed
/// `Ok` — a **multi-line** `git fetch` command (the newline/indent class), in a run dir
/// distinct from [`init_events`]'s.
fn run_events() -> Vec<TraceEvent> {
    vec![
        opened(
            2,
            None,
            NodeKind::Cmd,
            "d=/home/marisa/Projects/afkd; \\\n    git fetch --all --prune",
            "",
        ),
        closed(
            2,
            NodeStatus::Ok,
            1200,
            Some(OutSize::Lines(3)),
            None,
            None,
            None,
        ),
    ]
}

/// One **completed run**'s events as a sandboxed service persists them: an `in_sandbox` scope
/// root (id 1) wrapping one `cmd` work node (id 2), the root closing with `status` after
/// `elapsed_ms`. The shape the run-history fold reads a verdict and a wall time off — the root's
/// close — with a work node under it so the dir reads as a run at all, and a child close whose
/// own elapsed differs, so a fold that summed every close rather than the roots would read
/// differently. Shared by [`crate::backfill`]'s and [`crate::host`]'s run-history tests and by
/// criterion 14 below, so no two of them can disagree about what a run on disk looks like.
pub(crate) fn run_history_events(status: NodeStatus, elapsed_ms: u64) -> Vec<TraceEvent> {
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
pub(crate) fn run_dir(home: &std::path::Path, service: &str, run: &str) -> std::path::PathBuf {
    let dir = home.join(RUNS_LEAF).join(service).join(run);
    std::fs::create_dir_all(&dir).expect("mkdir run");
    dir
}

/// Stamps `dir`'s mtime so the backfill's mtime-ordered selection is deterministic (no sleeps),
/// mirroring `backfill`'s own test helper.
pub(crate) fn set_mtime(dir: &std::path::Path, secs_since_epoch: u64) {
    let f = std::fs::File::open(dir).expect("open dir");
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_since_epoch))
        .expect("set mtime");
}

/// A [`ServiceState`] for `service` with an explicit `busy_ms` — the shape a cold attach
/// seeds before backfill (`busy_ms == 0` for an idle service, non-zero for a mid-run one).
fn service_state_busy(service: &str, busy_ms: u64) -> ServiceState {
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
        next_ms: None,
        last_activity_ms: None,
        state_ms: None,
        runs_total: 0,
        run_failures_total: 0,
        run_time_total_ms: 0,
        ok_run_time_total_ms: 0,
    }
}

/// A not-busy [`ServiceState`] for `service` — the shape a cold attach seeds before backfill.
fn service_state(service: &str) -> ServiceState {
    service_state_busy(service, 0)
}

#[test]
fn multi_run_backfill_union_equals_live_union() {
    // Criterion 3: afkd_selfupdate's init (a guard, id 1) and each run (a cmd, id 2) persist
    // in *separate* run dirs. The live stream unions them; a single-latest-dir backfill would fold
    // only the run, dropping the guard on every restart. Fold the init then the run live, then
    // write them to two run dirs (init older than run by mtime) and fold via the real on-attach
    // `backfill_latest_runs`. Assert the multi-run backfill equals the live union node-for-node —
    // over one shared fixture (a guard/zero-output node + a multi-line cmd), so a green result is
    // the proof the guard survives the restart.
    let init = init_events();
    let run = run_events();

    // Live union: fold the init run then the run straight through one model.
    let mut live = seed_model("selfupdate");
    for ev in init.iter().chain(run.iter()) {
        live.apply_trace("selfupdate", ev.clone());
    }

    // Backfill: write the init run to dir A and the run to dir B, A older than B by mtime,
    // then fold the whole service through the real on-attach path.
    let home = tempfile::tempdir().expect("tempdir");
    let dir_a = run_dir(home.path(), "selfupdate", "260716-000000-init");
    let dir_b = run_dir(home.path(), "selfupdate", "260716-093015-run");
    write_trace_jsonl(&dir_a, &init);
    write_trace_jsonl(&dir_b, &run);
    // A run.log in each dir: the tree unions both runs, but the log stays latest-run-only (B).
    std::fs::write(
        dir_a.join(RUN_LOG_FILE),
        "260716 00:00:00.000 [selfupdate] init-line\n",
    )
    .expect("write log A");
    std::fs::write(
        dir_b.join(RUN_LOG_FILE),
        "260716 09:30:15.250 [selfupdate] run-line\n",
    )
    .expect("write log B");
    set_mtime(&dir_a, 1_000);
    set_mtime(&dir_b, 2_000);

    let mut backfill = seed_model("selfupdate");
    backfill_latest_runs(
        &mut backfill,
        &[service_state("selfupdate")],
        &kept_bases(home.path()),
    );

    let live_tree = card_trace(&live, "selfupdate");
    let backfill_tree = card_trace(&backfill, "selfupdate");

    // Both run roots survive and match the live union node-for-node.
    assert_eq!(
        live_tree.roots(),
        backfill_tree.roots(),
        "both the init (id 1) and run (id 2) roots survive the backfill"
    );
    assert_eq!(
        all_nodes(live_tree),
        all_nodes(backfill_tree),
        "the multi-run backfill equals the live union node-for-node"
    );
    // Sanity: the guard a single-latest-dir backfill would drop is present.
    assert_eq!(
        backfill_tree.get(1).expect("guard").kind,
        NodeKind::Guard,
        "the init guard is back in the backfilled tree"
    );

    // The tree unions both runs, but the log ring holds only the latest run's line.
    let card = backfill
        .cards
        .iter()
        .find(|c| c.name == "selfupdate")
        .expect("card");
    let log: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(
        log,
        vec!["[selfupdate] run-line"],
        "the log backfill stays latest-run-only while the tree unions both runs"
    );
}

/// The bases of a daemon whose state dir is `home`, with no live base: the kept corpus a
/// fixture writes under `<home>/runs`.
fn kept_bases(home: &std::path::Path) -> RunBases {
    RunBases::kept(home.join(RUNS_LEAF))
}

/// Seeds an n-card [`DashboardModel`] — the shape a cold attach builds from the snapshot before
/// anything folds into it, for a fixture spanning more than one service.
fn seed_models(services: &[&str]) -> DashboardModel {
    let cards = services
        .iter()
        .map(|name| CardModel::seed((*name).to_owned(), "interval 1h", false))
        .collect();
    DashboardModel::seed("127.0.0.1:8788", std::time::Instant::now(), cards)
}

/// Folds the **daemon-served** run backfill for `services` (each a `(name, busy)` pair, read off
/// `bases`) into a fresh model, exactly as a remote `afkd top` does:
/// [`crate::host::served_backfill_lines`] → the wire → `proto::from_line` →
/// `top::{trace_to_engine, apply_frame}` → the replay folds. Both served bursts are folded — the
/// **tree** ([`Frame::Backfill`] → `apply_replayed_trace`) and the **log** tail
/// ([`Frame::BackfillLog`] → `apply_served_log`) — so a loss anywhere in either round-trip shows
/// up as a tree or ring difference. Every hop is the production one.
fn fold_served_backfill(bases: &RunBases, services: &[(&str, bool)]) -> DashboardModel {
    use crate::proto::Frame;

    let names: Vec<&str> = services.iter().map(|(name, _)| *name).collect();
    let mut model = seed_models(&names);
    let targets: Vec<(String, bool)> = services
        .iter()
        .map(|(name, busy)| (name.to_string(), *busy))
        .collect();
    for line in crate::host::served_backfill_lines(bases, &targets) {
        match crate::proto::from_line::<Frame>(line.trim_end()) {
            Ok(Frame::Backfill(trace)) => {
                let (service, event) = crate::top::trace_to_engine(trace);
                model.apply_replayed_trace(&service, event);
            }
            Ok(Frame::BackfillLog(bl)) => {
                model.apply_served_log(
                    &bl.service,
                    crate::top::stamp_to_engine(bl.stamp),
                    bl.line,
                    bl.busy,
                    bl.last,
                );
            }
            other => panic!(
                "the daemon must serve `Frame::Backfill`/`Frame::BackfillLog` lines, got {other:?}"
            ),
        }
    }
    model
}

#[test]
fn remote_served_tree_equals_local_backfilled_tree() {
    // Criterion 5: a **local** client reads the daemon's `<state dir>/runs` itself; a
    // **remote** one cannot, so the daemon performs that read and serves the events over the
    // wire. Two paths, one datum — they must build the same tree, or `afkd @orion:8788 top`
    // renders a different history than `afkd top` on the same daemon.
    //
    // One shared on-disk fixture covering both shapes the reader has to get right: a busy
    // service mid-run (`web`, the adversarial `parity_events` in a single in-progress run dir,
    // with still-open ancestors) *and* a service whose init and run persist in **separate** run
    // dirs (`selfupdate`), which is what makes the shared window bound and the oldest→newest
    // ordering load-bearing rather than incidental.
    let home = tempfile::tempdir().expect("tempdir");
    let busy = run_dir(home.path(), "web", "260716-175936-m");
    write_trace_jsonl(&busy, &parity_events());
    set_mtime(&busy, 3_000);
    let init = run_dir(home.path(), "selfupdate", "260716-000000-init");
    let run = run_dir(home.path(), "selfupdate", "260716-093015-run");
    write_trace_jsonl(&init, &init_events());
    write_trace_jsonl(&run, &run_events());
    set_mtime(&init, 1_000);
    set_mtime(&run, 2_000);

    // Local: the client's own disk read (the path a UDS attach still takes, unchanged).
    let mut local = seed_models(&["web", "selfupdate"]);
    backfill_latest_runs(
        &mut local,
        &[service_state_busy("web", 4200), service_state("selfupdate")],
        &kept_bases(home.path()),
    );

    // Remote: the daemon's read, over the wire, folded as replayed history. `web` is the mid-run
    // (busy) service, `selfupdate` is not — the same busy states the local seed uses above.
    let remote = fold_served_backfill(
        &kept_bases(home.path()),
        &[("web", true), ("selfupdate", false)],
    );

    for service in ["web", "selfupdate"] {
        let local_nodes = all_nodes(card_trace(&local, service));
        assert!(
            !local_nodes.is_empty(),
            "{service} must have a backfilled tree at all — else this compares two empties",
        );
        assert_eq!(
            local_nodes,
            all_nodes(card_trace(&remote, service)),
            "{service}: the served backfill's engine→wire→engine hop is lossless and folds the \
             same tree the local disk read does",
        );
    }
    // Not vacuous on the multi-dir case: the served burst unioned both run dirs, so the init
    // guard a single-dir read would drop is present on the remote side too.
    assert_eq!(
        card_trace(&remote, "selfupdate")
            .get(1)
            .expect("the init guard")
            .kind,
        NodeKind::Guard,
    );
}

#[test]
fn remote_backfill_then_live_overlap_equals_live_only_tree() {
    // Criterion 6: the daemon registers the client *before*
    // it reads the disk, so the served backfill and the live stream overlap — and the live
    // nodes that follow are children of ancestors that arrived **only** in the backfill. Both
    // halves must fold as a purely-live client would:
    //
    // - the overlap folds **once** (`TraceTree::open` treats an identical same-id `Opened` as a
    //   no-op) — no duplicate sibling, no wiped subtree;
    // - the new leaves hang off their real ancestors. A live-only client never saw id1/id7, so
    //   `TraceTree`'s orphan rule 2 re-roots their children with `parent: None` — *permanently*,
    //   it never re-links — which leaves exactly a tree of bare leaves with no parent structure.
    //   Seeding the ancestors first is what keeps that rule from firing.
    //
    // `parity_events` is the mid-run fixture: id1 (the workflow root) and id7 are left open, so
    // they are precisely the pre-attach ancestors a remote client would otherwise be missing.
    //
    // The overlap starts at index 7, id8's `Opened`: ids 1..7 reach the remote client only
    // through the backfill.
    const OVERLAP_FROM: usize = 7;
    let events = parity_events();
    let new_live = [
        opened(
            9,
            Some(7),
            NodeKind::Tool,
            "Bash git commit -F - <<'EOF' fix(top): default the dashboard port…",
            "",
        ),
        opened(10, Some(1), NodeKind::Agent, "critic", "50-critique.md"),
        closed(
            9,
            NodeStatus::Ok,
            120,
            Some(OutSize::Lines(2)),
            None,
            None,
            None,
        ),
    ];

    // Live-only control: a client that saw the whole run on the wire, backfill or not.
    let mut live = seed_model("busy");
    for ev in events.iter().chain(new_live.iter()) {
        live.apply_trace("busy", ev.clone());
    }

    // Remote: the served backfill, then the `[register, read]` overlap replayed live, then the
    // genuinely new nodes. The overlap is the run's **tail** — the events flushed to disk while
    // the daemon was reading it, so they arrive from both sources (id8's `Opened` among them,
    // which is what puts `TraceTree::open`'s identical-`Opened` no-op under test). Everything
    // before it — ids 1..7, the ancestors — reaches this client **only** through the backfill,
    // so a served burst that dropped them would fail below rather than be papered over by a
    // whole-buffer replay.
    let home = tempfile::tempdir().expect("tempdir");
    let dir = run_dir(home.path(), "busy", "260716-093015-m");
    write_trace_jsonl(&dir, &events);
    set_mtime(&dir, 2_000);
    let mut remote = fold_served_backfill(&kept_bases(home.path()), &[("busy", true)]);
    assert!(
        matches!(events[OVERLAP_FROM], TraceEvent::Opened { .. }),
        "the overlap must carry a repeated `Opened`, not only closes",
    );
    for ev in events[OVERLAP_FROM..].iter().chain(new_live.iter()) {
        remote.apply_trace("busy", ev.clone());
    }

    let live_tree = card_trace(&live, "busy");
    let remote_tree = card_trace(&remote, "busy");
    assert_eq!(
        live_tree.roots(),
        remote_tree.roots(),
        "the served backfill + overlap keeps one root, like the live-only client",
    );
    assert_eq!(
        live_tree.len(),
        remote_tree.len(),
        "no duplicate node folded across the served-backfill↔live overlap",
    );
    assert_eq!(
        all_nodes(live_tree),
        all_nodes(remote_tree),
        "the served-backfill + overlap tree equals the live-only tree node-for-node",
    );

    // At the seam a re-rooting would come from: each live-only node still points at the backfilled
    // ancestor it opened under, rather than having been re-rooted.
    for (child, ancestor) in [(9, 7), (10, 1)] {
        assert_eq!(
            remote_tree.get(child).expect("the live node").parent,
            Some(ancestor),
            "node {child} must hang off backfilled ancestor {ancestor}, not re-root as an orphan",
        );
        assert!(
            remote_tree
                .get(ancestor)
                .expect("the backfilled ancestor")
                .children
                .contains(&child),
            "ancestor {ancestor} must list its live child {child}",
        );
    }
    assert!(
        !remote_tree.roots().contains(&9) && !remote_tree.roots().contains(&10),
        "a re-rooted live leaf is the reported bug: {:?}",
        remote_tree.roots(),
    );
}

/// The **shared** realistic/adversarial raw child-output bytes both log surfaces fold — the
/// exact bytes a run's capture hands its sink, before any stamping or sanitizing. It covers
/// the classes a plain `foo\n` fixture hides:
///
/// - a narration-tagged line (the `[service]` tag the transcript keeps verbatim),
/// - an **ANSI-SGR-coloured** line (cargo's real output),
/// - a **wide/unicode** path plus emoji,
/// - a **tab** and an **embedded `\r`** (a progress bar's in-place redraw),
/// - an **empty** line,
/// - a very **long** line (past any pane width),
/// - a **multi-line** write (one `write_line` carrying interior `\n`s, which both paths must
///   decompose into one entry per physical line),
/// - an **unterminated** child line mid-run (`printf '%s' …`), which `run.log` must end so
///   the record after it is not read back as the same line,
/// - It carries the `DEL` and the astral codepoint deliberately: without them the JSON
///   surface's no-exceptions assertion below would hold vacuously,
/// - and a final **unterminated** line (a run killed mid-write).
fn log_fixture() -> Vec<&'static [u8]> {
    vec![
        b"[web] cargo build --release\n",
        b"\x1b[1m\x1b[32m   Compiling\x1b[0m afkd-engine v0.1.0\n",
        "🚀 部署 /home/marisa/Projects/afkd/target/release/afkd\n".as_bytes(),
        b"col1\tcol2\rcol3\n",
        b"\n",
        b"warning: unused variable `xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx`\n",
        b"error[E0308]: mismatched types\n  --> src/main.rs:4:5\n   |\n4  |     42\n",
        b"[web] [printf] {\"items\":[{\"id\":\"a\"}]}",
        HOSTILE_TITLE_LINE.as_bytes(),
        b"[web] cat wedge.fifo",
    ]
}

/// The narration shape a forge trigger emits for a work item whose title a stranger typed
/// into a public board (a tracker plugin's claim line, reproduced here because
/// that builder lives in the plugin). Written with `\u{…}` escapes so this repo's sources
/// stay free of literal format characters.
const HOSTILE_TITLE_LINE: &str = "[kanban] claimed card \"\u{1b}[31mRED\u{1b}[0m \
     \u{1b}]0;pwned\u{7} \u{202e}EVIL\u{202c} 日本語テキスト \u{200b}\u{feff}\u{7f}\u{e0041}\"\n";

#[test]
fn backfilled_log_text_equals_live_folded_log_text() {
    // Criterion 4: the ring is fed from two places — the live `ChannelLogSink`
    // capture, and the on-attach backfill re-reading the run's persisted `run.log`. Both fold
    // the *same* source bytes, so both must produce the same ring text; anything else means a
    // mid-run attach renders a line differently from the client that watched it stream, and
    // the seam's content key could never match.
    //
    // The two are driven off ONE fan-out: a real `RunFileTee` whose primary is the live
    // `ChannelLogSink` and whose file half is the real `StampingSink` writing this run's
    // `run.log` — exactly the daemon's own wiring. Fold the live channel into one model, and
    // the file (via the real on-attach backfill) into another; assert the texts are identical.
    use std::sync::mpsc;
    use std::sync::Arc;

    use afkd_engine::log::{LogSink, LogStream, RunFileTee};
    use afkd_engine::logclock::LogClock;
    use afkd_tui::ChannelLogSink;

    /// A fixed-instant clock: the *stamps* deliberately differ between the two paths (two
    /// independent clock reads in production), so pinning one keeps the fixture deterministic
    /// while the assertion stays on the text.
    struct FixedClock(StampTime);
    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }

    let clock = Arc::new(FixedClock(stamp())) as Arc<dyn LogClock>;
    let (tx, rx) = mpsc::sync_channel(256);
    let live_sink = Arc::new(ChannelLogSink::new("web", tx, Arc::clone(&clock)));
    let tee = RunFileTee::new(Arc::clone(&clock), live_sink as Arc<dyn LogSink>);

    // The run on disk: a real (in-progress) run dir with a `trace.jsonl` beside the `run.log`
    // the tee writes, so the backfill's real-run filter keeps it.
    let home = tempfile::tempdir().expect("tempdir");
    let dir = run_dir(home.path(), "web", "260716-175936-m");
    write_trace_jsonl(&dir, &parity_events());
    tee.install(Box::new(
        std::fs::File::create(dir.join(RUN_LOG_FILE)).expect("create run.log"),
    ));
    for bytes in log_fixture() {
        tee.write_line(LogStream::Stdout, bytes);
    }
    tee.clear();
    set_mtime(&dir, 2_000);

    // Live: drain the capture channel through the same fold the wire client runs.
    let mut live = seed_model("web");
    for line in rx.try_iter() {
        live.apply_log(line);
    }

    // Backfill: fold the very same run's `run.log` off disk through the real on-attach path.
    let mut backfill = seed_model("web");
    backfill_latest_runs(
        &mut backfill,
        &[service_state_busy("web", 4200)],
        &kept_bases(home.path()),
    );

    let texts = |model: &DashboardModel| -> Vec<String> {
        model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .expect("card")
            .log
            .iter()
            .map(|e| e.text.clone())
            .collect()
    };
    let live_texts = texts(&live);
    let backfill_texts = texts(&backfill);

    // Not a trivially-equal pair of empty rings, and the multi-line write really was split.
    assert!(
        live_texts.len() > log_fixture().len(),
        "the multi-line write decomposed into more entries than writes: {live_texts:?}",
    );
    assert_eq!(
        live_texts, backfill_texts,
        "the same source bytes reach the ring as the same text on both the live and the \
         backfill path",
    );
    // Both paths yield printable-cell text: no escape, no embedded control byte, no newline.
    assert!(
        backfill_texts.iter().all(|t| !t.contains('\u{1b}')
            && !t.contains('\r')
            && !t.contains('\t')
            && !t.contains('\n')),
        "the backfilled text is printable-cell, like the live path's: {backfill_texts:?}",
    );
}

/// The invisible codepoints [`HOSTILE_TITLE_LINE`] carries. Named one by one rather than by
/// category, because the `Cf` predicate is `engine`-private and because naming them is what
/// makes the assertions below fail loudly if the fixture ever loses its teeth.
const HOSTILE_INVISIBLES: [char; 5] = ['\u{202e}', '\u{202c}', '\u{200b}', '\u{feff}', '\u{e0041}'];

#[test]
fn console_tui_and_json_surfaces_neutralize_one_hostile_line_alike() {
    // Criterion 16: one log line is rendered by **three** sibling surfaces — the
    // headless console (`StdioSink`), the interactive ring (`ChannelLogSink`) and the
    // structured stream (`JsonSink`, which also writes `daemon.log`). The line is not always
    // afkd's own text: a forge trigger narrates a tracker title a stranger typed. A surface
    // that did not neutralize it would hand that stranger a write primitive on the
    // operator's terminal.
    //
    // Asserted as parity over the shared fixture rather than three hand-written expectations:
    // (a) the console and the ring produce **byte-identical** text (they run the one
    // `sanitize_log_line`), and (b) none of the three lets an escape, a C0/DEL control or an
    // invisible format character through — the two render surfaces by dropping, the JSON
    // surface by escaping, which (c) must stay lossless.
    use std::sync::mpsc;
    use std::sync::Arc;

    use afkd_engine::log::{JsonSink, LogSink, LogStream};
    use afkd_engine::logclock::LogClock;
    use afkd_engine::logtext::sanitize_console_bytes;
    use afkd_engine::testutil::RecordingSink;
    use afkd_tui::ChannelLogSink;

    struct FixedClock(StampTime);
    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }

    let clock = Arc::new(FixedClock(stamp())) as Arc<dyn LogClock>;
    let (tx, rx) = mpsc::sync_channel(256);
    let ring = ChannelLogSink::new("hostile_intake", tx, Arc::clone(&clock));
    let recorded = RecordingSink::shared();
    let json = JsonSink::with_sink(
        "hostile_intake",
        Arc::clone(&clock),
        Arc::clone(&recorded) as Arc<dyn LogSink>,
    );

    // The same source bytes down all three paths. The console surface is read the way a
    // terminal reads it: one buffer per write, split back into physical lines.
    let mut console_texts: Vec<String> = Vec::new();
    for bytes in log_fixture() {
        ring.write_line(LogStream::Stdout, bytes);
        json.write_line(LogStream::Stdout, bytes);
        for chunk in sanitize_console_bytes(bytes).split_inclusive(|&b| b == b'\n') {
            let body = chunk.strip_suffix(b"\n").unwrap_or(chunk);
            console_texts
                .push(String::from_utf8(body.to_vec()).expect("printable cells are UTF-8"));
        }
    }
    let ring_texts: Vec<String> = rx.try_iter().map(|l| l.line).collect();

    // (a) The strong parity: the console and the ring render one source line the same way,
    // byte for byte, in order — not two expectations that happen to agree today.
    assert_eq!(
        console_texts, ring_texts,
        "the console and the log ring must render the same source bytes identically",
    );

    // (b) No exceptions on any surface. The JSON surface is read as its **raw record bytes**,
    // where an escape is ASCII text and a survivor is not.
    let json_records: Vec<String> = recorded
        .lines()
        .into_iter()
        .map(|(_, bytes)| String::from_utf8(bytes).expect("a JSON record is UTF-8"))
        .collect();
    for (surface, texts) in [
        ("console", &console_texts),
        ("ring", &ring_texts),
        ("json", &json_records),
    ] {
        for text in texts {
            let body = text.strip_suffix('\n').unwrap_or(text);
            assert!(
                !body
                    .chars()
                    .any(|c| (c as u32) < 0x20 || c == '\x7f' || HOSTILE_INVISIBLES.contains(&c)),
                "the {surface} surface let an escape, control or invisible through: {body:?}",
            );
        }
    }

    // (c) Non-vacuity, both ways. The fixture really carried every class on input…
    let raw: String = log_fixture()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert!(
        raw.contains('\u{1b}') && raw.contains('\u{7f}'),
        "ESC + DEL"
    );
    for c in HOSTILE_INVISIBLES {
        assert!(raw.contains(c), "U+{:04X} in the fixture", c as u32);
    }
    // …and what survives is *sanitized*, not suppressed: the readable run is still readable.
    let rendered = ring_texts.join("\n");
    assert!(
        rendered.contains("RED")
            && rendered.contains("EVIL")
            && rendered.contains("日本語テキスト"),
        "the readable residue must survive: {rendered}",
    );
    // The JSON surface escapes rather than drops, so its records must still decode back to
    // the exact source text — including the astral tag char, which only survives a correct
    // surrogate pair.
    assert_eq!(json_records.len(), log_fixture().len());
    for (record, bytes) in json_records.iter().zip(log_fixture()) {
        let value: serde_json::Value = serde_json::from_str(record)
            .unwrap_or_else(|e| panic!("record is not JSON: {e}\n{record}"));
        let source = String::from_utf8_lossy(bytes);
        assert_eq!(
            value["message"].as_str().expect("a message field"),
            source.strip_suffix('\n').unwrap_or(&source),
            "the JSON record must round-trip its source line losslessly",
        );
    }
}

#[test]
fn remote_served_log_equals_local_backfilled_log() {
    // Criterion 10: the log ring is seeded from two places for the *same* run.log
    // — a **local** client reads the file itself (`backfill_latest_runs`), a **remote** one has
    // the daemon read it and serve the tail over the wire (`served_backfill_lines` →
    // `Frame::BackfillLog` → `apply_served_log`). Both must reach the ring as byte-identical text,
    // or `afkd @orion:8788 top` renders a mid-run scrollback differently from `afkd top` on the
    // same daemon — and the content-keyed seam could never match across the transports.
    //
    // One shared on-disk fixture: an adversarial `run.log` written through the **real**
    // `StampingSink` (via `RunFileTee`'s file branch, exactly the daemon's own wiring) from the
    // shared `log_fixture()` bytes — escapes, wide unicode, a tab + embedded `\r`, an empty line,
    // a very long line, a multi-line write, and a killed run's unterminated tail. Not two
    // hand-written expected rings: the two surfaces are asserted equal over the shared fixture.
    use std::sync::Arc;

    use afkd_engine::log::{LogSink, LogStream, RunFileTee};
    use afkd_engine::logclock::LogClock;

    /// A fixed-instant clock, so the persisted stamps are deterministic without sleeping.
    struct FixedClock(StampTime);
    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }
    /// A no-op primary: only the tee's stamped file branch (this run's `run.log`) is read here.
    struct NullSink;
    impl LogSink for NullSink {
        fn write_line(&self, _: LogStream, _: &[u8]) {}
    }

    let clock = Arc::new(FixedClock(stamp())) as Arc<dyn LogClock>;
    let tee = RunFileTee::new(clock, Arc::new(NullSink) as Arc<dyn LogSink>);

    // A real (in-progress) run dir with a `trace.jsonl` beside the `run.log` the tee stamps, so
    // the backfill's real-run filter keeps it and the served tail anchors on it.
    let home = tempfile::tempdir().expect("tempdir");
    let dir = run_dir(home.path(), "web", "260716-175936-m");
    write_trace_jsonl(&dir, &parity_events());
    tee.install(Box::new(
        std::fs::File::create(dir.join(RUN_LOG_FILE)).expect("create run.log"),
    ));
    for bytes in log_fixture() {
        tee.write_line(LogStream::Stdout, bytes);
    }
    tee.clear();
    set_mtime(&dir, 2_000);

    // Ring A — local: the client's own disk read, as a busy (mid-run) service.
    let mut local = seed_model("web");
    backfill_latest_runs(
        &mut local,
        &[service_state_busy("web", 4200)],
        &kept_bases(home.path()),
    );

    // Ring B — remote: the daemon's read, over the wire, folded as a busy service (so the seam is
    // armed on the `last` served line, exactly as the local path arms it after its pushes).
    let remote = fold_served_backfill(&kept_bases(home.path()), &[("web", true)]);

    let texts = |model: &DashboardModel| -> Vec<String> {
        model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .expect("card")
            .log
            .iter()
            .map(|e| e.text.clone())
            .collect()
    };
    let (a, b) = (texts(&local), texts(&remote));

    // Not a trivially-equal pair of empty rings, and the multi-line write really was split.
    assert!(
        a.len() > log_fixture().len(),
        "the multi-line write decomposed into more entries than writes: {a:?}",
    );
    assert_eq!(
        a, b,
        "the served log tail reaches the ring as the same text the local backfill folds",
    );
    // Both transports yield printable-cell text: no escape, no embedded control byte, no newline.
    for (label, ring) in [("local", &a), ("remote", &b)] {
        assert!(
            ring.iter().all(|t| !t.contains('\u{1b}')
                && !t.contains('\r')
                && !t.contains('\t')
                && !t.contains('\n')),
            "the {label} ring is printable-cell: {ring:?}",
        );
    }
}

#[test]
fn namespaced_service_writes_and_reads_one_segment() {
    // Criterion 7: a namespaced service's run dir is derived twice — by the
    // **writer** (`scratch_root`'s `runs_base(..).join(name_segment(name))`) and by the
    // on-attach **reader** (`backfill_latest_runs`). They must not drift, or a service writes
    // to one dir and attaches to an empty pane from another. Assert it over one shared
    // fixture: compose the writer's dir, write the run *there*, then let the real reader find
    // it from the qualified name alone — no hand-written path on the reader side.
    // The identity comes from a package (lang-v2 §3.6): `<package>.<name>`, with a digit and
    // an underscore that must survive the encoding.
    const SERVICE: &str = "lunchbox.deploy_2";

    let config = crate::testconfig::load_tree(&[
        ("daemon.afkd", "import \"lunchbox\"\n"),
        (
            "lunchbox/lunchbox.afkd",
            "import \"afkd\"; import \"service:interval\"\n\n\
             deploy_2 :: service(interval) {\n  every 1h\n\n  \
             on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        ),
    ]);
    let svc = &config.services[0];
    assert_eq!(svc.name, SERVICE, "identity keeps its spelling");

    // Writer side: the exact composition `scratch_root` performs, minus its env read.
    let home = tempfile::tempdir().expect("tempdir");
    let written = crate::runs_base(&config, Some(home.path()), &svc.root)
        .join(afkd_lang::name_segment(&svc.name));
    assert_eq!(
        written,
        home.path().join(RUNS_LEAF).join("lunchbox.deploy_2"),
        "the writer encodes the identity into one path segment",
    );

    // Plant a real run under the dir the *writer* chose, with the adversarial fixture.
    let run = written.join("260721-171415-card-4uXsZDD0-1");
    std::fs::create_dir_all(&run).expect("mkdir run");
    write_trace_jsonl(&run, &parity_events());
    std::fs::write(
        run.join(RUN_LOG_FILE),
        "260721 17:14:15.250 [lunchbox.deploy_2] 🚀 deploy ok — 部署 ✓\n",
    )
    .expect("write log");
    set_mtime(&run, 2_000);

    // Reader side: the real on-attach backfill, given only the qualified wire name.
    let mut model = seed_model(SERVICE);
    backfill_latest_runs(
        &mut model,
        &[service_state(SERVICE)],
        &kept_bases(home.path()),
    );

    // The reader found the writer's dir: the whole fixture tree and the log line are folded.
    let live = fold_tree(&parity_events());
    assert_eq!(
        all_nodes(card_trace(&model, SERVICE)),
        all_nodes(&live),
        "the on-attach reader folds the run the writer's dir composition wrote",
    );
    let card = model
        .cards
        .iter()
        .find(|c| c.name == SERVICE)
        .expect("card");
    let log: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(log, vec!["[lunchbox.deploy_2] 🚀 deploy ok — 部署 ✓"]);
}

/// The service the two drop surfaces below pull, and the fixture's orphan: namespaced,
/// wide-unicode-iconed, and — the adversarial part — sharing its leaf name with
/// `gamlaste.rutin` and its *prefix* with `older.chore_backup`, so a drop that matched on
/// a segment or a prefix instead of the whole name would take a neighbour with it.
pub(crate) const STOPPED_ORPHAN: &str = "older.chore";

/// The dashboard the stop-edge drop is folded against, as the daemon would replay it:
/// a three-member `gamla` group (one of them a wide-unicode leaf), a *second*
/// group whose name has `gamla` as a prefix and whose member has the orphan's leaf name,
/// and one bare un-namespaced service that belongs to no group at all.
///
/// Shared with `host.rs`'s stop-edge tests, which seed the daemon registry from this same
/// list — so the daemon-side prune and the client-side fold are asserted over one fixture.
pub(crate) fn orphan_group_snapshot() -> Vec<ServiceState> {
    let entry = |name: &str, group: &str, icon: &str, label: &str, state: &str, orphan: bool| {
        ServiceState {
            name: name.to_owned(),
            state: state.to_owned(),
            trigger_label: label.to_owned(),
            trigger_detail: format!("{label} · seeded by the parity fixture"),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: group.to_owned(),
            icon: icon.to_owned(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_capacity: None,
            waiting_on: None,
            orphan,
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
    };
    vec![
        // The orphan: removed from the config, still running until the stop edge, so it
        // carries the 🪦 bit the daemon folded in at the reload that orphaned it.
        entry(
            STOPPED_ORPHAN,
            "gamla",
            "🗄️",
            "Every 1h..2h",
            "stopped",
            true,
        ),
        // Its prefix-sharing sibling, still configured — it must survive the drop.
        entry("older.chore_backup", "gamla", "🔹", "Daily", "idle", false),
        // A third member, wide unicode leaf: `gamla`'s count has to roll it up.
        entry("gamla.清理", "gamla", "🧹", "Filesystem", "idle", false),
        // A different group that has `gamla` as a *name prefix*, holding the orphan's leaf.
        entry("gamlaste.rutin", "gamlaste", "📦", "Manual", "idle", false),
        // A bare, un-namespaced service: a root peer row under no header.
        entry("solo", "", "", "Every 5m", "idle", false),
    ]
}

/// [`orphan_group_snapshot`] folded into a [`DashboardModel`] through the real
/// `ServiceEvent::Added` reducer — the same fold a reload-added service takes — so the
/// fixture's cards carry their group, icon and trigger exactly as the client builds them.
fn orphan_group_model() -> DashboardModel {
    let now = std::time::Instant::now();
    let mut model = DashboardModel::seed("/sock", now, Vec::new());
    for svc in orphan_group_snapshot() {
        model.apply(
            afkd_tui::ServiceEvent::Added {
                service: svc.name,
                spec: afkd_tui::ServiceSpec {
                    trigger_label: svc.trigger_label,
                    trigger_detail: svc.trigger_detail,
                    trigger_fields: svc.trigger_fields,
                    confined: svc.confined,
                    group: svc.group,
                    icon: svc.icon,
                    description: svc.description,
                    is_poller: svc.is_poller,
                    ..afkd_tui::ServiceSpec::default()
                },
            },
            now,
        );
    }
    // The board boots **flat** (ADR-0066 amendment), which has no group headers at all, and this
    // parity reads the group rollups — so park the fixture in the grouped tree. The cards arrive
    // as post-seed `Added` folds, so nothing seeded the collapse set; the rollup count is the
    // same either way.
    model.apply_intent(afkd_tui::model::UiIntent::ViewToggle);
    model
}

/// How many services the tree rolls up under `group`'s header — read out of the *rendered*
/// row sequence, so the number is the one the header's rollup cells fold and a group key fans
/// over (and the one the confirm modal titles as its blast radius), not a recount.
fn group_members(model: &DashboardModel, group: &str) -> Option<usize> {
    model.visible_rows().into_iter().find_map(|row| match row {
        afkd_tui::model::VisibleRow::Group { name, members, .. } if name == group => Some(members),
        _ => None,
    })
}

fn card_names(model: &DashboardModel) -> Vec<&str> {
    model.cards.iter().map(|c| c.name.as_str()).collect()
}

#[test]
fn a_stop_edge_drop_folds_like_a_reload_drop_on_both_surfaces() {
    // Criterion 8: a stopped orphan's card is pulled by an out-of-band
    // `Meta::Dropped` frame, while a reload's `dropped` verdict rides `Meta::Reloaded`. Two
    // frames, one verdict — so they must fold identically. Assert it over one shared fixture
    // rather than two hand-written expectations: same card set, same group rollups, read off
    // each model with the same readers.
    use afkd_engine::log::LogSink;
    use std::collections::HashMap;
    use std::sync::Arc;

    let before = orphan_group_model();
    assert_eq!(
        group_members(&before, "gamla"),
        Some(3),
        "the fixture's group rolls up all three of its members"
    );

    let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
    let fold = |frame: Frame| {
        let mut model = before.clone();
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let repaint = crate::top::apply_frame(frame, &mut model, &sink_for, &mut sinks);
        (model, repaint)
    };

    let (stop_edge, stop_repaint) = fold(Frame::Meta(Meta::Dropped {
        service: STOPPED_ORPHAN.to_owned(),
    }));
    let (reload, _) = fold(Frame::Meta(Meta::Reloaded {
        message: "Config reloaded · 1 removed".into(),
        outcome: ReloadOutcome::Applied,
        added: Vec::new(),
        changed: Vec::new(),
        orphaned: Vec::new(),
        adopted: Vec::new(),
        stale: Vec::new(),
        dropped: vec![STOPPED_ORPHAN.to_owned()],
        order: Vec::new(),
        warnings: Vec::new(),
    }));

    // Parity, half one: the surviving card set. The prefix-sharing sibling and the
    // same-leaf-name member of the neighbouring group are still there on both.
    assert_eq!(
        card_names(&stop_edge),
        card_names(&reload),
        "the two drop surfaces leave the same cards standing",
    );
    assert!(
        !card_names(&stop_edge).contains(&STOPPED_ORPHAN),
        "the stopped orphan's card is gone: {:?}",
        card_names(&stop_edge),
    );

    // Parity, half two: every group's rollup, including the untouched neighbours — and the
    // criterion that the count *drops by one*, read the same way before and after.
    for group in ["gamla", "gamlaste"] {
        assert_eq!(
            group_members(&stop_edge, group),
            group_members(&reload, group),
            "the two drop surfaces agree on `{group}`'s member count",
        );
    }
    assert_eq!(
        group_members(&stop_edge, "gamla"),
        group_members(&before, "gamla").map(|n| n - 1),
        "dropping a member decrements its group's count",
    );
    assert_eq!(
        group_members(&stop_edge, "gamlaste"),
        group_members(&before, "gamlaste"),
        "the neighbouring group that shares a name prefix and a leaf name is untouched",
    );
    assert_eq!(
        stop_repaint,
        crate::top::Repaint::Now,
        "a drop repaints now"
    );
}

/// A minted `instances auto` copy of the fixture's `older.chore_backup` base: namespaced,
/// `.1`-suffixed, and carrying the base's own group/icon/trigger — the seed the daemon
/// builds through `service_state` and pushes on a spawn.
fn minted_copy() -> ServiceState {
    let base = orphan_group_snapshot()
        .into_iter()
        .find(|s| s.name == "older.chore_backup")
        .expect("the fixture defines the base");
    ServiceState {
        name: "older.chore_backup.1".to_owned(),
        state: "starting".to_owned(),
        ..base
    }
}

#[test]
fn a_pool_spawn_folds_like_a_reload_add_on_both_surfaces() {
    // One verdict, two frames: an `instances auto` mint pushes `Meta::Spawned`, while a
    // reload's `added` list rides `Meta::Reloaded`. Both mean "here is a new card with its
    // full seed, and here is where it goes", so they must fold identically — asserted over
    // one shared adversarial fixture (a namespaced, wide-unicode-iconed base whose leaf
    // name is shared by a neighbouring group and whose *prefix* is shared by a sibling),
    // not two hand-written expectations.
    use afkd_engine::log::LogSink;
    use std::collections::HashMap;
    use std::sync::Arc;

    let before = orphan_group_model();
    let copy = minted_copy();
    // The order the daemon's `pool_order` splices: the copy directly after its base.
    let order: Vec<String> = vec![
        STOPPED_ORPHAN.to_owned(),
        "older.chore_backup".to_owned(),
        copy.name.clone(),
        "gamla.清理".to_owned(),
        "gamlaste.rutin".to_owned(),
        "solo".to_owned(),
    ];

    let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
    let fold = |frame: Frame| {
        let mut model = before.clone();
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let repaint = crate::top::apply_frame(frame, &mut model, &sink_for, &mut sinks);
        (model, repaint)
    };

    let (spawn, spawn_repaint) = fold(Frame::Meta(Meta::Spawned {
        service: Box::new(copy.clone()),
        order: order.clone(),
    }));
    let (reload, _) = fold(Frame::Meta(Meta::Reloaded {
        message: "Config reloaded · 1 added".into(),
        outcome: ReloadOutcome::Applied,
        added: vec![copy.clone()],
        changed: Vec::new(),
        orphaned: Vec::new(),
        adopted: Vec::new(),
        stale: Vec::new(),
        dropped: Vec::new(),
        order,
        warnings: Vec::new(),
    }));

    // Parity, half one: the card set **and its order** — the whole point of carrying the
    // spliced order is that the copy lands beside its base, not appended at the end.
    assert_eq!(
        card_names(&spawn),
        card_names(&reload),
        "the two add surfaces leave the same cards in the same order",
    );
    assert_eq!(
        card_names(&spawn)
            .iter()
            .position(|n| *n == copy.name.as_str()),
        card_names(&spawn)
            .iter()
            .position(|n| *n == "older.chore_backup")
            .map(|k| k + 1),
        "the minted copy sits directly after its base: {:?}",
        card_names(&spawn),
    );

    // Parity, half two: the group rollups, including the untouched neighbours — the copy
    // joins its base's group rather than minting a group of its own off the `.1` suffix, and
    // there it joins its base's **row**: the base and its copy are one multi-copy family
    // (ADR-0047 #8, as amended 2026-10-20), so the group still counts one service for them.
    for group in ["gamla", "gamlaste"] {
        assert_eq!(
            group_members(&spawn, group),
            group_members(&reload, group),
            "the two add surfaces agree on `{group}`'s member count",
        );
    }
    assert_eq!(
        group_members(&spawn, "gamla"),
        group_members(&before, "gamla"),
        "the mint joins its base's row, not its group's count",
    );
    for model in [&spawn, &reload] {
        let row = model
            .row_card("older.chore_backup")
            .and_then(|c| c.family.as_ref())
            .expect("the base and its copy fold into one family row");
        assert_eq!(row.copies, 2);
        assert_eq!(model.row_name(&copy.name), "older.chore_backup");
    }

    // Parity, half three: the card itself — the seed fields a mint must not blank, read off
    // both models the same way.
    let card_of = |model: &DashboardModel| {
        let card = model
            .cards
            .iter()
            .find(|c| c.name == copy.name)
            .expect("the minted card exists");
        (
            card.trigger_label.clone(),
            card.trigger_detail.clone(),
            card.icon.clone(),
            card.group.clone(),
        )
    };
    assert_eq!(card_of(&spawn), card_of(&reload));
    assert_eq!(
        card_of(&spawn),
        (
            "Daily".to_owned(),
            "Daily · seeded by the parity fixture".to_owned(),
            "🔹".to_owned(),
            "gamla".to_owned(),
        ),
        "the minted card carries its base's metadata, not a husk",
    );
    assert_eq!(
        spawn_repaint,
        crate::top::Repaint::Now,
        "a mint repaints now"
    );
}

#[test]
fn the_local_and_remote_activity_seeds_read_the_same_wire_value() {
    // Criterion 9: `Last Activity` is one number, produced once by the daemon (which boot-seeds
    // it from the run dirs) and consumed identically by both transports. A **remote** client
    // seeds from the snapshot alone (`seed_from_snapshot`); a **local** one runs that same seed
    // and then the on-attach disk backfill on top. The local path holds no second opinion: the
    // newest run dir by mtime, un-filtered, would report an empty arming dir's mint time as
    // activity, and the two paths would disagree by hours. Both seams here
    // are the **real** functions, over one shared disk that carries exactly the adversarial
    // shape that would split them: a real run *plus* an abandoned arming dir that is the newest by
    // mtime, under a packaged `pkg.name` service.
    use std::time::{Duration, Instant};

    const SERVICE: &str = "lunchbox.develop";
    let target = crate::top::Target::Uds("/tmp/s".into());

    // One disk: the real run (the adversarial fixture) plus the arming dir the daemon minted at
    // its last restart, newest by mtime.
    let home = tempfile::tempdir().expect("tempdir");
    let real = run_dir(
        home.path(),
        "lunchbox.develop",
        "260722-195851-card-OiK8vKh1-1",
    );
    write_trace_jsonl(&real, &parity_events());
    std::fs::write(
        real.join(RUN_LOG_FILE),
        "260722 19:58:51.021 [lunchbox.develop] 🚀 部署 cargo build --release\n",
    )
    .expect("write log");
    set_mtime(&real, 1_000);
    let arming = run_dir(home.path(), "lunchbox.develop", "260723-024614");
    std::fs::write(arming.join(RUN_LOG_FILE), b"").expect("empty run.log");
    set_mtime(&arming, 3_000);

    // The wire value the daemon crossed for this service: a modest ~2m, distinguishable from
    // either dir's mtime and comfortably under any runner's monotonic uptime.
    let wire = ServiceState {
        last_activity_ms: Some(120_000),
        ..service_state(SERVICE)
    };

    // Remote: the snapshot seed alone — a TCP client has no disk of its own.
    let remote = crate::top::seed_from_snapshot(
        std::slice::from_ref(&wire),
        "9.9.9",
        &target,
        None,
        0,
        None,
        &[],
    );
    // Local: the same seed, then the real on-attach backfill over the disk above.
    let mut local = crate::top::seed_from_snapshot(
        std::slice::from_ref(&wire),
        "9.9.9",
        &target,
        None,
        0,
        None,
        &[],
    );
    backfill_latest_runs(
        &mut local,
        std::slice::from_ref(&wire),
        &kept_bases(home.path()),
    );

    // The local client really did read that disk — so its agreement below is parity, not a
    // backfill that silently did nothing.
    assert!(
        !card_trace(&local, SERVICE).is_empty(),
        "the local backfill folded the planted run",
    );

    let now = Instant::now();
    let age = |model: &DashboardModel| -> Duration {
        now.saturating_duration_since(
            model
                .cards
                .iter()
                .find(|c| c.name == SERVICE)
                .expect("card")
                .last_activity_at
                .expect("the wire's value seeds both paths"),
        )
    };
    let (local_age, remote_age) = (age(&local), age(&remote));
    assert!(
        local_age.abs_diff(remote_age) < Duration::from_millis(500),
        "one wire value, one age: local read {local_age:?}, remote read {remote_age:?}",
    );
    assert!(
        local_age >= Duration::from_secs(115) && local_age <= Duration::from_secs(125),
        "and it is the wire's ~2m, not either dir's mtime: {local_age:?}",
    );

    // The blank arm, over that same disk: the daemon says this service has never run, so both
    // paths render blank. The local one must not reach for the arming dir's mtime — the very
    // divergence this criterion removes.
    let blank = ServiceState {
        last_activity_ms: None,
        ..service_state(SERVICE)
    };
    let remote_blank = crate::top::seed_from_snapshot(
        std::slice::from_ref(&blank),
        "9.9.9",
        &target,
        None,
        0,
        None,
        &[],
    );
    let mut local_blank = crate::top::seed_from_snapshot(
        std::slice::from_ref(&blank),
        "9.9.9",
        &target,
        None,
        0,
        None,
        &[],
    );
    backfill_latest_runs(
        &mut local_blank,
        std::slice::from_ref(&blank),
        &kept_bases(home.path()),
    );
    for (label, model) in [("local", &local_blank), ("remote", &remote_blank)] {
        assert!(
            model.cards[0].last_activity_at.is_none(),
            "a blank wire value stays blank on the {label} path, over a trace-bearing disk",
        );
    }
}

#[test]
fn the_local_and_remote_run_history_seeds_read_the_same_wire_value() {
    // Criterion 14: the four run-history counters are produced once, by the daemon, off its own
    // run dirs — and consumed identically by both transports. A **remote** client seeds from the
    // snapshot alone (`seed_from_snapshot`); a **local** one runs that same seed and then the
    // on-attach disk backfill on top, which must not hold a second opinion about how many runs
    // there were or how long they took. Every seam here is the **real** function, over one disk
    // carrying the adversarial shape: an ok run, a failed run, a dir killed mid-run (an open
    // root), a lone `sandbox` lifecycle wrapper, and an abandoned trace-less arming dir that is
    // the newest by mtime — all under a packaged `pkg.name` service.
    use std::time::Duration;

    const SERVICE: &str = "lunchbox.develop";
    let target = crate::top::Target::Uds("/tmp/s".into());

    let home = tempfile::tempdir().expect("tempdir");
    let plant = |run: &str, events: &[TraceEvent], mtime: u64| {
        let dir = run_dir(home.path(), "lunchbox.develop", run);
        write_trace_jsonl(&dir, events);
        set_mtime(&dir, mtime);
    };
    plant(
        "260819-093015-card-70qVKLzs-1",
        &run_history_events(NodeStatus::Ok, 90_000),
        1_000,
    );
    plant(
        "260819-101500-card-70qVKLzs-2",
        &run_history_events(NodeStatus::Failed, 60_000),
        2_000,
    );
    // Killed mid-run: the root never closed, so it is no run at all.
    plant(
        "260819-110000-card-70qVKLzs-3",
        &run_history_events(NodeStatus::Ok, 30_000)[..2],
        3_000,
    );
    // A reload's empty `init` under `in_sandbox`: a lone scope wrapper, not a run.
    plant(
        "260819-110500",
        &[
            opened(1, None, NodeKind::Sandbox, "lunchbox.sandbox", ""),
            closed(1, NodeStatus::Ok, 12, None, None, None, None),
        ],
        4_000,
    );
    // The arming dir the daemon minted at its last restart: no trace at all, newest by mtime.
    let arming = run_dir(home.path(), "lunchbox.develop", "260819-111500");
    std::fs::write(arming.join(RUN_LOG_FILE), b"").expect("empty run.log");
    set_mtime(&arming, 5_000);

    // The wire value the daemon crosses for this service — produced by the **real** boot seed
    // over that disk, not hand-written, so the numbers below are the ones a daemon would send.
    let runs_base = home.path().join(RUNS_LEAF);
    let seed = [service_state(SERVICE)];
    let corpus = crate::backfill::RunCorpus {
        bases: RunBases::kept(runs_base),
        keeps_every_run: HashSet::from([SERVICE.to_owned()]),
    };
    let folded = crate::backfill::run_history_seed(&corpus, &seed)
        .remove(SERVICE)
        .expect("the disk carries a run history");
    assert_eq!(
        (
            folded.runs_total,
            folded.run_failures_total,
            folded.run_time_total_ms,
            folded.ok_run_time_total_ms,
        ),
        (2, 1, 150_000, 90_000),
        "two countable runs: one ok 90s, one failed 60s — the mid-run, lifecycle and arming \
         dirs contribute nothing",
    );
    let wire = ServiceState {
        runs_total: folded.runs_total,
        run_failures_total: folded.run_failures_total,
        run_time_total_ms: folded.run_time_total_ms,
        ok_run_time_total_ms: folded.ok_run_time_total_ms,
        ..service_state(SERVICE)
    };

    // Remote: the snapshot seed alone — a TCP client has no disk of its own.
    let remote = crate::top::seed_from_snapshot(
        std::slice::from_ref(&wire),
        "9.9.9",
        &target,
        None,
        0,
        None,
        &[],
    );
    // Local: the same seed, then the real on-attach backfill over the disk above.
    let mut local = crate::top::seed_from_snapshot(
        std::slice::from_ref(&wire),
        "9.9.9",
        &target,
        None,
        0,
        None,
        &[],
    );
    backfill_latest_runs(
        &mut local,
        std::slice::from_ref(&wire),
        &kept_bases(home.path()),
    );

    // The local client really did read that disk — so its agreement below is parity, not a
    // backfill that silently did nothing.
    assert!(
        !card_trace(&local, SERVICE).is_empty(),
        "the local backfill folded the planted runs",
    );

    let counters = |model: &DashboardModel| {
        let card = model
            .cards
            .iter()
            .find(|c| c.name == SERVICE)
            .expect("card");
        (card.runs, card.fail, card.busy_total, card.ok_busy_total)
    };
    assert_eq!(
        counters(&local),
        counters(&remote),
        "one wire value, one run history on both transports",
    );
    assert_eq!(
        counters(&remote),
        (2, 1, Duration::from_secs(150), Duration::from_secs(90),),
        "…and it is the daemon's folded history, not a client-session zero",
    );
}

/// The shared fixture ([`parity_events`]) with every id shifted by `offset` — one run of the
/// adversarial shapes, minted from a different point in a service's id sequence. The per-service
/// allocator is monotonic within a generation and re-minted across one, so a fixture spanning a
/// re-mint needs the *same* nodes at two different id bases; rebasing keeps every label, detail
/// and stamp identical so a difference between the two folds below can only be structural.
fn rebased_parity_events(offset: u64) -> Vec<TraceEvent> {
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

#[test]
fn reconnected_tree_equals_tree_connected_since_the_generation_began() {
    // Criterion 11: "connect `afkd top` at any instant and see exactly what you would
    // have, had you been connected from the first millisecond" is the whole contract, so it is
    // asserted directly rather than approximated by two hand-written expected trees.
    //
    // One disk spanning a daemon **re-mint**: gen A's surviving run carries the *high* ids a
    // long-lived generation ends on (115..122 — its low-id runs having aged off the window), then
    // the fresh allocator's two runs (1..8, 9..16). Folded two ways over that one fixture:
    //
    //   (a) **streamed live**, event by event in disk order — the client that never disconnected.
    //       It is wiped at the re-mint by `TraceTree::open`'s generation guard, so what it holds
    //       is, by construction, the newest generation only;
    //   (b) **read back from disk** through the real on-attach `backfill_latest_runs` — the client
    //       that just reconnected.
    //
    // They must be structurally equal. Each of two flaws breaks it: without the fold
    // guard, (a) keeps gen A's higher ids as its frontier while (b) does not; with the fold guard
    // but a collision-only reader, (b) ships gen A's events and the fold wipes *mid-run*, leaving
    // the newest run as a set of parentless leaves. The runs are all real runs, no runless
    // lifecycle dir — that one narrow exception (a reload's lone `sandbox` wrapper keeps the
    // previous generation on screen) is deliberately outside the contract, and is covered where it
    // is made, in `backfill::the_seed_and_tree_agree_on_which_dirs_are_runs`.
    let gen_a = rebased_parity_events(114);
    let gen_b_first = rebased_parity_events(0);
    let gen_b_second = rebased_parity_events(8);

    // (a) The client connected since before gen A: every event, in disk order, off the wire.
    let mut live = seed_model("discuss");
    for ev in gen_a
        .iter()
        .chain(gen_b_first.iter())
        .chain(gen_b_second.iter())
    {
        live.apply_trace("discuss", ev.clone());
    }

    // (b) The client that just attached: the same runs on disk, in three run dirs with ascending
    // mtimes, read through the real on-attach path.
    let home = tempfile::tempdir().expect("tempdir");
    for (i, (run, events)) in [
        ("260725-085816-card-WOvS53gF-1", &gen_a),
        ("260726-071130-card-XpQlJp0g-1", &gen_b_first),
        ("260726-073813-card-0i36mqOA-1", &gen_b_second),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = run_dir(home.path(), "discuss", run);
        write_trace_jsonl(&dir, events);
        set_mtime(&dir, 1_000 + i as u64);
    }
    let mut reconnected = seed_model("discuss");
    backfill_latest_runs(
        &mut reconnected,
        &[service_state_busy("discuss", 4200)],
        &kept_bases(home.path()),
    );

    let live_tree = card_trace(&live, "discuss");
    let reconnected_tree = card_trace(&reconnected, "discuss");

    // Legible failures first, then the whole-tree structural equality.
    assert_eq!(
        live_tree.roots(),
        reconnected_tree.roots(),
        "the reconnecting client holds the same runs, no more and no fewer",
    );
    assert_eq!(
        all_nodes(live_tree),
        all_nodes(reconnected_tree),
        "a reconnected tree equals the tree of a client connected since the generation began",
    );

    // Not vacuous: both really did trim to gen B's two runs, ancestors intact — not two empties,
    // and not two trees that agree on a decapitated shape.
    assert_eq!(
        reconnected_tree.roots(),
        &[1, 9],
        "gen B's two runs are the tree; gen A is out of the window by design",
    );
    assert_eq!(
        all_nodes(reconnected_tree).len(),
        16,
        "both runs fold whole"
    );
    assert_eq!(
        reconnected_tree
            .get(9)
            .expect("the newest run's root")
            .children,
        vec![10, 11, 12, 13, 14, 15, 16],
        "the newest run keeps its own children — the decapitation signature is absent",
    );
    // Gen A is absent from the tree, but its trace is still on disk for `afkd trace`.
    assert!(
        reconnected_tree.get(115).is_none(),
        "no gen A node is retained on either side",
    );
    let gen_a_back = read_trace_events(
        &home
            .path()
            .join(RUNS_LEAF)
            .join("discuss")
            .join("260725-085816-card-WOvS53gF-1")
            .join(TRACE_FILE),
    );
    assert_eq!(
        gen_a_back.len(),
        gen_a.len(),
        "the skipped generation's run still reads back in full",
    );
}

/// One status document as a *live* daemon serves it — the fixture criterion 15 renders twice.
/// Deliberately adversarial where the report actually formats: two packaged names, one
/// service mid-run with a non-ASCII breadcrumb and a live `run_started_ms` (the `run` column's
/// moving half) beside one settled with a completed run and a `last_run` age, non-zero
/// tokens/cost on both (so the header's usage clause and the per-service `$` column are on the
/// line at all), and a failure count that is not zero.
fn status_document(now_ms: u64) -> String {
    let started = now_ms - (2 * 3600 + 14 * 60) * 1000;
    let last_ok = now_ms - 8_000;
    let run_started = now_ms - 41 * 60 * 1000 - 3_000;
    format!(
        r#"{{"pid":8123,"config_path":"/h/.config/afkd/afkd.conf","started_ms":{started},
          "updated_ms":{now_ms},"exited_ms":null,"exit_reason":null,"services":[
          {{"name":"lunchbox.develop","state":"busy","runs":12,"failures":0,"errors":0,
            "breadcrumb":"claim card · München","last_error":null,"last_run":null,
            "tokens":184320,"turns":9,"cost":3.10,"busy_ms":0,"run_started_ms":{run_started}}},
          {{"name":"noodles.discuss","state":"idle","runs":3,"failures":1,"errors":0,
            "breadcrumb":null,"last_error":"run_cmd `sh -c \"boom\"` failed","last_run":
              {{"at_ms":{last_ok},"outcome":"ok","duration_ms":372000}},
            "tokens":4096,"turns":2,"cost":0.92,"busy_ms":372000,"run_started_ms":null}}]}}"#
    )
}

#[test]
fn the_local_and_remote_status_reports_render_one_document_the_same_way() {
    // Criterion 15: `afkd status` reads one document over two transports — off the local
    // snapshot file, or off the wire from the daemon an `@host` target names — and prints one
    // report either way. So the endpoint may buy exactly one thing, the header's `afkd@…:`
    // prefix; every service line must come out byte-identical. Rendered from the **same**
    // document with the same `pid` and the same `now`, which is the only setting where the
    // comparison is deterministic (two live reports move on `runs`, `run …` and `last … ago`).
    const NOW: u64 = 1_756_908_000_000;
    const ENDPOINT: &str = "orion:8788";
    let document = status_document(NOW);

    let local = crate::render_status(Some(&document), Some(8123), NOW, None);
    let remote = crate::render_status(Some(&document), Some(8123), NOW, Some(ENDPOINT));

    assert_eq!(
        local.running, remote.running,
        "the liveness verdict is the document's, not the transport's"
    );
    assert_eq!(
        local.lines[1..],
        remote.lines[1..],
        "the two transports formatted the service lines differently"
    );
    assert_eq!(
        remote.lines[0],
        local.lines[0].replacen("afkd:", &format!("afkd@{ENDPOINT}:"), 1),
        "the headers differ by more than the endpoint insertion"
    );
    // Not vacuous: the fixture really puts every moving column on the lines being compared —
    // the live `run` tail and the run in flight, the `$` cost column, the unicode breadcrumb, a
    // non-zero `fail`, and an age that is `now`-relative.
    let busy = &local.lines[1];
    assert!(
        busy.contains("runs 12")
            && busy.contains("run 41m03s")
            && busy.contains("this run 41m03s")
            && busy.contains("$3.10")
            && busy.contains("[claim card · München]"),
        "the busy line lost a column: {busy:?}"
    );
    let idle = &local.lines[2];
    assert!(
        idle.contains("fail 1") && idle.contains("$0.92") && idle.contains("last ok 8s ago"),
        "the idle line lost a column: {idle:?}"
    );
    assert!(
        local.lines[0].contains("up 2h14m") && local.lines[0].contains("188416 tok · $4.02"),
        "the header lost its uptime or usage clause: {:?}",
        local.lines[0]
    );
}

/// One [`Meta::Reloaded`] frame as a live daemon really broadcasts it, for the `outcome` the
/// caller names — the fixture criterion 17 folds through both surfaces, and the one the
/// reload client's own outcome table is driven over. Returns the frame and the `message`
/// riding on it, so a caller asserts against the fixture's own text rather than a copy.
///
/// The three shapes were read off a real daemon (`SIGHUP` against an isolated home), not
/// invented:
///
/// - `Applied` carries the rich reconcile verdicts a config edit produces — an added
///   service, a metadata-changed one, an orphaned and a re-adopted name, a stale and a
///   dropped one, plus the post-reload config order — over the adversarial names the
///   `orphan_group_snapshot` fixture already owns (namespaced, wide-unicode-iconed, one leaf
///   name shared across two groups), and its summary names five non-zero verdicts. It also
///   carries the loaded config's [`reload_warnings`], which neither surface may let into the
///   verdict line.
/// - `Failed` carries the loader's own single-line fault inside the `Reload failed · … ·
///   previous config still active` sentence, with **no** verdicts and no warnings — the
///   shape only its outcome key tells apart on the wire from the no-change reload.
/// - `Unknown` is an **older** daemon's applied reload: the verdicts and the success-shaped
///   prose are all there, and only the missing outcome key says the daemon never answered
///   the question. The trap the client must not fall into, so the fixture sets it. Such a
///   daemon spells no warnings either.
pub(crate) fn reload_fixture(outcome: ReloadOutcome) -> (Frame, String) {
    let snapshot = orphan_group_snapshot();
    let entry = |name: &str| {
        snapshot
            .iter()
            .find(|s| s.name == name)
            .expect("the shared fixture defines this service")
            .clone()
    };
    let message = match outcome {
        ReloadOutcome::Failed => {
            "Reload failed · unknown property in service block: bogus_key (line 4) \
             · previous config still active"
        }
        // The same success-shaped summary for both the honest apply and the older daemon's
        // silent one: what separates them is the outcome field, never the prose.
        ReloadOutcome::Applied | ReloadOutcome::Unknown => {
            "Config reloaded · 1 added, 1 changed, 1 removed, 1 orphaned, 1 adopted"
        }
    }
    .to_owned();
    // A build fault reaches the clients as the **bare** frame: it reconciled nothing, so it
    // carries no verdict at all — so only the outcome key tells it from a no-change
    // reload.
    let verdicts = !matches!(outcome, ReloadOutcome::Failed);
    let names = |names: &[&str]| -> Vec<String> {
        if verdicts {
            names.iter().map(|n| (*n).to_owned()).collect()
        } else {
            Vec::new()
        }
    };
    let seeds = |seeds: Vec<ServiceState>| if verdicts { seeds } else { Vec::new() };
    let frame = Frame::Meta(Meta::Reloaded {
        message: message.clone(),
        outcome,
        added: seeds(vec![minted_copy()]),
        changed: seeds(vec![ServiceState {
            group: "gamla".to_owned(),
            ..entry("gamla.清理")
        }]),
        orphaned: names(&[STOPPED_ORPHAN]),
        adopted: names(&["gamlaste.rutin"]),
        stale: names(&["older.chore_backup"]),
        dropped: names(&["solo"]),
        order: names(&[
            "older.chore_backup",
            "older.chore_backup.1",
            "gamla.清理",
            "gamlaste.rutin",
        ]),
        warnings: if outcome == ReloadOutcome::Applied {
            reload_warnings()
        } else {
            Vec::new()
        },
    });
    (frame, message)
}

/// The config warnings an applied [`reload_fixture`] frame carries, rendered through the
/// config layer's own `Display` exactly as the daemon puts them on the wire rather than
/// written out by hand: an unknown model with its near match, in a file under a wide-unicode
/// directory, and a suggestion-less one — the one shape whose line has no `→` fix column.
pub(crate) fn reload_warnings() -> Vec<String> {
    use afkd_lang::ConfigWarning;
    use std::path::PathBuf;
    [
        ConfigWarning::UnknownModel {
            agent: "deploy·デプロイ".to_owned(),
            model: "opus-4-8".to_owned(),
            line: 7,
            suggestion: Some("claude-opus-4-8".to_owned()),
            file: PathBuf::from("/srv/afkd/サービス/daemon.afkd"),
        },
        ConfigWarning::UnknownModel {
            agent: "selfdev_critic".to_owned(),
            model: "gpt-5".to_owned(),
            line: 42,
            suggestion: None,
            file: PathBuf::from("/srv/afkd/サービス/daemon.afkd"),
        },
    ]
    .iter()
    .map(ToString::to_string)
    .collect()
}

#[test]
fn the_reload_line_a_script_prints_equals_the_one_the_footer_flashes() {
    // Criterion 17: `afkd reload`'s contract is that a script reads the one-line outcome the
    // dashboard footer flashes — so the two are read off the *same* frame, through each
    // surface's own real code path (`apply_frame` → `flash_message` for the footer,
    // `reloadclient::classify` for the verb), and compared to each other. The footer's line
    // is the script's sentence behind the status line's class glyph, so the comparison goes
    // through the one renderer that adds it (`Notice::text`) rather than a hand-typed `✕ `.
    use afkd_engine::log::LogSink;
    use std::collections::HashMap;
    use std::sync::Arc;

    const ENDPOINT: &str = "orion:8788";
    let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };

    for outcome in [ReloadOutcome::Applied, ReloadOutcome::Failed] {
        let (frame, message) = reload_fixture(outcome);
        let mut model = orphan_group_model();
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let now = std::time::Instant::now();
        crate::top::apply_frame(frame.clone(), &mut model, &sink_for, &mut sinks);
        let flashed = model.flash_message(now).expect("a reload posts a flash");

        let (report, _) = crate::reloadclient::classify(&frame, ENDPOINT)
            .expect("a reload frame resolves the command");
        let rendered = afkd_tui::Notice::Reload {
            message: report.line.clone(),
            failed: !report.ok,
        }
        .text();
        assert_eq!(
            rendered, flashed,
            "the {outcome:?} reload reads differently to a script than to the footer"
        );
        assert_eq!(
            flashed.starts_with("✕ "),
            outcome == ReloadOutcome::Failed,
            "only a failed reload is a refusal on the status line: {flashed:?}"
        );
        // Not vacuous on either side: both really carry the daemon's own sentence, and the
        // bit the two surfaces *do* differ on is the exit code — which only the verb has.
        assert_eq!(
            report.line, message,
            "the daemon's text crosses undecorated"
        );
        assert_eq!(
            report.ok,
            outcome == ReloadOutcome::Applied,
            "only the footer is outcome-blind; the verb's exit code is not"
        );
    }

    // The one deliberate difference, stated rather than left implicit: an **older** daemon's
    // frame carries a success-shaped sentence and no outcome, so the verb must not print it
    // bare — it prefixes a statement about the invocation and fails. The daemon's own words
    // still ride along, so nothing the footer would have shown is lost.
    let (frame, message) = reload_fixture(ReloadOutcome::Unknown);
    let mut model = orphan_group_model();
    let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
    let now = std::time::Instant::now();
    crate::top::apply_frame(frame.clone(), &mut model, &sink_for, &mut sinks);
    assert_eq!(
        model.flash_message(now),
        Some(message.clone()),
        "the footer flashes an older daemon's prose exactly as it always did, claiming it \
         neither a success nor a refusal"
    );
    let (report, _) = crate::reloadclient::classify(&frame, ENDPOINT)
        .expect("a reload frame resolves the command");
    assert!(!report.ok, "no outcome is not a success: {report:?}");
    assert!(
        report.line.starts_with("afkd reload: ") && report.line.ends_with(&message),
        "the skew line prefixes rather than replaces the daemon's text: {:?}",
        report.line
    );
}

// --- criterion 18: the run listing, local and served ------------------------------------

/// The clock the run-corpus fixture is written against: every run's stamp is an offset before
/// this, so a listing rendered at this `now` reads fixed, plausible ages (`2h14m ago`) with no
/// dependence on the wall clock at test time.
pub(crate) const CORPUS_NOW_MS: u64 = 1_757_000_000_000;

/// One `run.log` line for a corpus fixture's run dir — enough to give the dir a second
/// stattable file, which is what [`backfill::recorded_activity_at`](crate::backfill) reads.
pub(crate) const RUN_LOG_LINE: &str = "260905 10:18:31.250 [lunchbox.develop] claim card\n";

/// The corpus fixture's packaged service, as the daemon really knows one.
pub(crate) const CORPUS_QUALIFIED: &str = "lunchbox.develop";

/// Its on-disk segment — the spelling the listing prints, and the one `afkd trace` resolves.
pub(crate) const CORPUS_SEGMENT: &str = "lunchbox.develop";

/// The same service shouted. A name's identity ignores case, so this is a **third**
/// spelling of one corpus, not a fourth service — the reader that folds it wrong starts a
/// second run dir beside the first.
pub(crate) const CORPUS_SHOUTED: &str = "LUNCHBOX.DEVELOP";

/// The corpus fixture's `instances auto` pool copy: a real service no config lists, so its
/// segment is the *only* name anything can give it.
pub(crate) const CORPUS_POOL_COPY: &str = "afkd.discuss.1";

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

/// Writes one run dir under `home/runs/<segment>/<run>` — a `trace.jsonl` through the **real**
/// [`JsonlTraceSink`], a `run.log` beside it, and a stamped mtime so the ordering is
/// deterministic without sleeps. `events` empty writes no trace at all: the **abandoned arming
/// dir** a service that armed and never ran leaves behind.
///
/// `age_secs` is how long **before** [`CORPUS_NOW_MS`] the run last wrote, and it is stamped on
/// the dir *and* on both of its files: the dir's mtime is what `recent_run_dirs` orders on,
/// while the files' is what `recorded_activity_at` — and so the listing's `WHEN` column —
/// reads. Stamping only the dir would leave every row's age pinned to the wall clock at test
/// time, which is exactly how a `now`-blind renderer passes vacuously.
pub(crate) fn write_corpus_run(
    home: &std::path::Path,
    segment: &str,
    run: &str,
    events: &[TraceEvent],
    age_secs: u64,
) -> std::path::PathBuf {
    let dir = run_dir(home, segment, run);
    if !events.is_empty() {
        write_trace_jsonl(&dir, events);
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

/// The **shared** realistic/adversarial run corpus: the fixture criterion 18 folds through both
/// transports, and the one `crate::runs`'s own reason table and ordering assertions read. It
/// carries every class a real corpus does and a synthetic one usually does not:
///
/// - a **packaged** service with **three** runs — one ok, one **failed**, one
///   **unfinished** (an open root) — so the verdict column has all three values;
/// - under that same service, a runless **lifecycle** dir and a trace-less **arming** dir,
///   both stamped **newer** than every run it holds, so a reader that capped before filtering
///   would list the service as empty;
/// - a flat single-run service, so the grouping has a second group to order against;
/// - an `instances auto` **pool copy** (`afkd.discuss.1`), a service no config lists and only
///   its segment can name;
/// - a `Skipped` root (a false guard, which the daemon reported as a successful run).
///
/// Returns the home; the corpus is at `home/runs`.
pub(crate) fn run_corpus() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("tempdir");
    let root = home.path();
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-071002-card-Ef1Xj2xH-1",
        &corpus_run(NodeStatus::Ok, 1_082_000),
        6 * 3600 + 22 * 60,
    );
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-074410-card-0uVBm0aV-1",
        &corpus_run(NodeStatus::Failed, 259_000),
        5 * 3600 + 51 * 60,
    );
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-101831-card-DW0mkCWQ-1",
        &corpus_unfinished(),
        2 * 3600 + 14 * 60,
    );
    // Newer than every run above, and neither of them is one.
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-110000-reload",
        &corpus_lifecycle(),
        3600,
    );
    write_corpus_run(root, CORPUS_SEGMENT, "260905-110500-armed", &[], 55 * 60);

    write_corpus_run(
        root,
        CORPUS_POOL_COPY,
        "260904-235959-card-Zz9-1",
        &corpus_run(NodeStatus::Skipped, 12_000),
        9 * 3600 + 60,
    );
    write_corpus_run(
        root,
        "web",
        "260905-090000-i",
        &corpus_run(NodeStatus::Ok, 900),
        4 * 3600 + 30 * 60,
    );
    home
}

#[test]
fn the_local_and_remote_run_listings_render_one_corpus_the_same_way() {
    // The local arm renders the rows it folded; the remote arm renders the rows a JSON
    // document carried. So the two are folded **once**, from the same disk, and rendered both
    // ways: any field that fails to round-trip, and any column the wire path spells
    // differently, reddens here rather than in an e2e.
    const ENDPOINT: &str = "orion:8788";
    let now = CORPUS_NOW_MS;
    let home = run_corpus();
    let base = home.path().join(RUNS_LEAF);
    let rows = crate::runs::collect(&RunBases::kept(base), None, crate::RUNS_LIMIT)
        .expect("the corpus lists");

    let local = crate::render_runs(&rows, now, None);
    let crossed = crate::runs::from_document(&crate::runs::to_document(&rows));
    assert_eq!(crossed, rows, "a row field did not survive the document");
    let remote = crate::render_runs(&crossed, now, Some(ENDPOINT));

    assert_eq!(
        remote.lines[1..],
        local.lines[..],
        "the two transports formatted the listing differently"
    );
    assert_eq!(
        remote.lines[0],
        format!("afkd@{ENDPOINT}: 5 runs across 3 services"),
        "the endpoint line buys more than the daemon's name"
    );
    // Not vacuous: the compared lines really carry every column that can move — the pool
    // copy's segment, a long run id, all three outcomes, a `now`-relative age and a `-` for
    // the unfinished run's duration.
    let body = local.lines[1..].join("\n");
    assert!(body.contains(CORPUS_POOL_COPY), "{body}");
    assert!(body.contains("260905-101831-card-DW0mkCWQ-1"), "{body}");
    for outcome in ["ok", "failed", "unfinished"] {
        assert!(
            body.contains(outcome),
            "the {outcome} row went missing:\n{body}"
        );
    }
    assert!(body.contains(" ago"), "{body}");
    assert!(body.contains("18m02s"), "the TOOK column: {body}");
}

/// The split corpus's run in flight under the live base, its `with queue` block waiting.
pub(crate) const SPLIT_LIVE_RUN: &str = "260905-101831-card-DW0mkCWQ-1";

/// The lane [`SPLIT_LIVE_RUN`] waits on: wide, so a column measured in chars shears.
pub(crate) const SPLIT_LANE: &str = "ops.重い-heavy";

/// The split corpus's failed run caught mid-copy, so its dir is in both bases.
pub(crate) const SPLIT_COPIED_RUN: &str = "260905-091500-card-Vo4Gf4Hx-1";

/// The split corpus's service with no kept corpus at all, only a run in flight.
pub(crate) const SPLIT_LIVE_ONLY: &str = "web";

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

/// The **shared** run corpus split across a daemon's two bases, as a `keep_runs on_fail`
/// service leaves it: under the kept base a failed run and a failed run copied there whole,
/// and under the live base that copy's source, not yet deleted, a run in flight waiting in a
/// `with queue` block (the adversarial [`rebased_parity_events`] with still-open nodes and a
/// wide lane, beside a multi-line `run.log`), and a second service with only a run in
/// flight. One daemon generation, so ids rise across the runs and the tree window spans
/// them all. Returns the state dir, the temp dir and the bases off them, laid out as
/// [`crate::ephemeral_runs_base`] lays the live one.
pub(crate) fn split_corpus() -> (tempfile::TempDir, tempfile::TempDir, RunBases) {
    let state = tempfile::tempdir().expect("tempdir");
    let temp = tempfile::tempdir().expect("tempdir");
    let live_home = crate::ephemeral_runs_base(temp.path())
        .parent()
        .expect("the live base has a parent")
        .to_path_buf();
    write_corpus_run(
        state.path(),
        CORPUS_SEGMENT,
        "260905-074410-card-0uVBm0aV-1",
        &split_root(1, NodeStatus::Failed, 259_000),
        5 * 3600 + 51 * 60,
    );
    for home in [state.path(), live_home.as_path()] {
        write_corpus_run(
            home,
            CORPUS_SEGMENT,
            SPLIT_COPIED_RUN,
            &split_root(2, NodeStatus::Failed, 61_000),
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
        10 * 60,
    );
    let bases = RunBases {
        kept: Some(state.path().join(RUNS_LEAF)),
        live: Some(crate::ephemeral_runs_base(temp.path())),
    };
    (state, temp, bases)
}

#[test]
fn a_run_in_flight_reads_alike_off_the_live_base_on_both_transports() {
    // Criterion 20: a `keep_runs on_fail` run lives in the live base until it ends, and a
    // failed one is copied to the kept base before its source goes. A local client reads both
    // bases off its own disk, a remote one has the daemon read them and serve the result, so
    // the tree, the log ring and the listing are each folded both ways off one split corpus.
    const ENDPOINT: &str = "orion:8788";
    let (_state, _temp, bases) = split_corpus();
    let services = [(CORPUS_SEGMENT, true), (SPLIT_LIVE_ONLY, true)];

    let mut local = seed_models(&[CORPUS_SEGMENT, SPLIT_LIVE_ONLY]);
    backfill_latest_runs(
        &mut local,
        &[
            service_state_busy(CORPUS_SEGMENT, 4200),
            service_state_busy(SPLIT_LIVE_ONLY, 600),
        ],
        &bases,
    );
    let remote = fold_served_backfill(&bases, &services);
    let texts = |model: &DashboardModel, service: &str| -> Vec<String> {
        model
            .cards
            .iter()
            .find(|c| c.name == service)
            .expect("card")
            .log
            .iter()
            .map(|e| e.text.clone())
            .collect()
    };
    for (service, _) in services {
        let nodes = all_nodes(card_trace(&local, service));
        assert!(!nodes.is_empty(), "{service}: nothing backfilled");
        assert_eq!(
            nodes,
            all_nodes(card_trace(&remote, service)),
            "{service}: the served live-base tree differs from the local one",
        );
        assert_eq!(
            texts(&local, service),
            texts(&remote, service),
            "{service}: the served live-base log differs from the local one",
        );
    }
    // Not vacuous: the tree spans the kept runs and the one in flight, its open wait among
    // them, and the log is the live run's own scrollback.
    let tree = card_trace(&local, CORPUS_SEGMENT);
    for id in [1, 2, 11, 30] {
        assert!(tree.get(id).is_some(), "node {id} was not backfilled");
    }
    assert_eq!(tree.get(30).expect("the wait").label, SPLIT_LANE);
    let ring = texts(&local, CORPUS_SEGMENT);
    assert!(
        ring.iter().any(|line| line.contains("🚀 部署")),
        "the live run's log did not backfill: {ring:?}",
    );

    let rows = crate::runs::collect(&bases, None, crate::RUNS_LIMIT).expect("the bases list");
    let crossed = crate::runs::from_document(&crate::runs::to_document(&rows));
    assert_eq!(crossed, rows, "a row field did not survive the document");
    let local = crate::render_runs(&rows, CORPUS_NOW_MS, None);
    let remote = crate::render_runs(&crossed, CORPUS_NOW_MS, Some(ENDPOINT));
    assert_eq!(
        remote.lines[1..],
        local.lines[..],
        "the two transports listed the split corpus differently",
    );
    assert_eq!(
        remote.lines[0],
        format!("afkd@{ENDPOINT}: 4 runs across 2 services"),
        "the run caught mid-copy must list once",
    );
    let named: Vec<(&str, &str)> = rows
        .iter()
        .map(|row| (row.service.as_str(), row.run.as_str()))
        .collect();
    assert_eq!(
        named,
        vec![
            (SPLIT_LIVE_ONLY, "260905-120000-i"),
            (CORPUS_SEGMENT, SPLIT_LIVE_RUN),
            (CORPUS_SEGMENT, SPLIT_COPIED_RUN),
            (CORPUS_SEGMENT, "260905-074410-card-0uVBm0aV-1"),
        ],
    );
    assert!(
        local.lines[2].ends_with(&format!("waiting on {SPLIT_LANE}")),
        "{:?}",
        local.lines,
    );
}

// --- criterion 19: one lane's capacity, on the wire and on the board -----------------------

/// One lane's services as a daemon really serves them, plus the broadcast that moves that
/// lane — the fixture criterion 19 folds through both surfaces. Returns
/// `(snapshot, frame, lane, capacity)`, so a caller asserts against the fixture's own lane and
/// number rather than a copy.
///
/// Adversarial by construction, because every trap here is one the fold has already had to be
/// taught: the lane is **namespaced and wide-unicode** (`ops.媒体`, 8 cells over 6 chars),
/// **two** services sit on it — one qualified, one bare — and one of those two is a husk that
/// learned its lane from a live `Queued` event and so reports no capacity at all; a third is on
/// a *different* lane whose capacity the frame must not touch; and a fourth is on **no** lane, the
/// `""` trap `model.rs:4305-4312` guards, which an unguarded match would stamp a phantom capacity
/// onto.
pub(crate) fn queue_lane_fixture() -> (Vec<ServiceState>, Frame, String, u32) {
    let lane = "ops.媒体".to_owned();
    let capacity = 3;
    let on = |name: &str, group: &str, queue: &str, capacity: Option<u32>| ServiceState {
        name: name.to_owned(),
        group: group.to_owned(),
        queue: queue.to_owned(),
        queue_priority: if queue.is_empty() { "" } else { "high" }.to_owned(),
        queue_capacity: capacity,
        ..blank_state()
    };
    let services = vec![
        on("ops.holder", "ops", &lane, Some(1)),
        // The husk: on the lane, and carrying no capacity at all.
        on("waiter", "", &lane, None),
        on("ops.packer", "ops", "build", Some(1)),
        on("lunchbox.develop", "lunchbox", "", None),
    ];
    let frame = Frame::Meta(Meta::QueueCapacity {
        queue: lane.clone(),
        capacity,
    });
    (services, frame, lane, capacity)
}

/// A wire snapshot entry with nothing named — the shape a daemon that omits every optional
/// field sends. Callers fill only what their case is about.
fn blank_state() -> ServiceState {
    ServiceState {
        name: String::new(),
        state: "armed".to_owned(),
        trigger_label: "Every 1h".to_owned(),
        trigger_detail: "interval · every 1h".to_owned(),
        trigger_fields: Vec::new(),
        confined: false,
        busy_ms: 0,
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
        next_ms: None,
        last_activity_ms: None,
        state_ms: None,
        runs_total: 0,
        run_failures_total: 0,
        run_time_total_ms: 0,
        ok_run_time_total_ms: 0,
    }
}

#[test]
fn the_width_a_script_reads_equals_the_width_the_dashboard_folds() {
    // Criterion 19: `afkd queue heavy 3`'s contract is that a script reads the capacity the
    // dashboard is showing — so both are read off the *same* broadcast, through each surface's
    // own real code path (`apply_frame` → the card fold for the board,
    // `queueclient::answered_capacity` for the verb), and compared to each other as numbers.
    use afkd_engine::log::LogSink;
    use std::collections::HashMap;
    use std::sync::Arc;

    let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
    let (services, frame, lane, capacity) = queue_lane_fixture();

    let now = std::time::Instant::now();
    let mut model = DashboardModel::seed("/sock", now, Vec::new());
    model.set_lanes(crate::top::lane_readings(&[
        LaneState {
            name: "build".into(),
            capacity: 1,
            ..LaneState::default()
        },
        LaneState {
            name: lane.clone(),
            capacity: 1,
            ..LaneState::default()
        },
    ]));
    for svc in &services {
        model.apply(
            afkd_tui::ServiceEvent::Added {
                service: svc.name.clone(),
                spec: afkd_tui::ServiceSpec {
                    trigger_label: svc.trigger_label.clone(),
                    trigger_detail: svc.trigger_detail.clone(),
                    group: svc.group.clone(),
                    queue: svc.queue.clone(),
                    queue_priority: svc.queue_priority.clone(),
                    queue_capacity: svc.queue_capacity,
                    ..afkd_tui::ServiceSpec::default()
                },
            },
            now,
        );
    }
    let before: Vec<Option<u32>> = model.cards.iter().map(|c| c.queue_capacity).collect();

    let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
    crate::top::apply_frame(frame.clone(), &mut model, &sink_for, &mut sinks);
    let scripted = crate::queueclient::answered_capacity(&frame, &lane)
        .expect("the broadcast names the lane the verb asked about");

    // Both cards on the lane read exactly what the script prints — including the husk, which
    // was carrying no capacity at all a moment ago.
    let on_lane: Vec<&CardModel> = model.cards.iter().filter(|c| c.queue == lane).collect();
    assert_eq!(
        on_lane.len(),
        2,
        "the fixture puts two services on the lane"
    );
    for card in &on_lane {
        assert_eq!(
            card.queue_capacity,
            Some(scripted),
            "`{}` shows a different capacity than a script reads",
            card.name
        );
    }
    // Not vacuous on either side: the number really moved, and it is the fixture's.
    assert_eq!(scripted, capacity);
    assert_ne!(
        before,
        model
            .cards
            .iter()
            .map(|c| c.queue_capacity)
            .collect::<Vec<_>>(),
        "the frame moved nothing at all, so the parity above proves nothing"
    );
    // …and the parity is not a stamp-everything bug: the other lane's card and the lane-less
    // one keep the capacities they had.
    for card in model.cards.iter().filter(|c| c.queue != lane) {
        let seeded = services
            .iter()
            .find(|s| s.name == card.name)
            .expect("every card came from the fixture");
        assert_eq!(
            card.queue_capacity, seeded.queue_capacity,
            "`{}` is not on the lane and must not have moved",
            card.name
        );
    }
    // The verb's own half of that guard: a broadcast for a lane it did not ask about reports
    // no capacity at all, so it is never mistaken for this command's answer.
    assert_eq!(crate::queueclient::answered_capacity(&frame, "build"), None);
    // The band's row for the lane moved on the same frame, and the other lane's did not.
    assert_eq!(
        band_lanes(&model),
        [
            ("build".to_owned(), 1, 0, 0),
            (lane.clone(), scripted, 0, 0)
        ]
    );
}

/// The `Queues` band's rows as (lane, capacity, held, waiting), in render order.
fn band_lanes(model: &DashboardModel) -> Vec<(String, u32, usize, usize)> {
    model
        .visible_rows()
        .iter()
        .filter_map(|row| match row {
            afkd_tui::model::VisibleRow::Queue {
                lane,
                capacity,
                held,
                waiting,
            } => Some(((*lane).to_owned(), *capacity, *held, *waiting)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_queue_reads_and_the_band_read_one_lane_table() {
    // One table, the daemon's, read by `afkd queue` and by the `Queues` band. Adversarial
    // where a second census would split from it: a wide-unicode qualified lane, a paused lane
    // with a taker waiting at the door, a lane held past a narrowing, and a lane no service's
    // `queue` names, which only a `with queue(…)` block reaches. Every card's badge is idle, so
    // a band that counted badges would read zero everywhere.
    let lane = |name: &str, capacity, held, waiting| LaneState {
        name: name.to_owned(),
        capacity,
        held,
        waiting,
        declared: capacity,
    };
    let lanes = vec![
        lane("gpu", 1, 1, 0),
        lane("ops.媒体-重い", 2, 1, 1),
        lane("over", 1, 2, 0),
        lane("paused", 0, 0, 1),
    ];
    let services = vec![
        ServiceState {
            name: "ops.encode".into(),
            group: "ops".into(),
            queue: "ops.媒体-重い".into(),
            queue_capacity: Some(2),
            ..blank_state()
        },
        ServiceState {
            name: "over.held".into(),
            queue: "over".into(),
            queue_capacity: Some(1),
            ..blank_state()
        },
        ServiceState {
            name: "paused.ingest".into(),
            queue: "paused".into(),
            queue_capacity: Some(0),
            ..blank_state()
        },
        ServiceState {
            name: "lunchbox.blocker".into(),
            group: "lunchbox".into(),
            ..blank_state()
        },
    ];
    let model = crate::top::seed_from_snapshot(
        &services,
        "9.9.9",
        &crate::top::Target::Uds("/sock".into()),
        None,
        0,
        None,
        &lanes,
    );
    assert!(model.cards.iter().all(|c| c.badge == afkd_tui::Badge::Idle));
    let band = band_lanes(&model);

    // The listing names the band's lanes in the band's order, at the band's capacities.
    let listing = crate::queueclient::list_report(Some(&lanes), "/sock");
    assert!(listing.ok, "{listing:?}");
    let listed: Vec<(String, u32)> = listing
        .line
        .lines()
        .map(|row| {
            let (name, capacity) = row.split_once("  ").expect("a lane and its capacity");
            let capacity = capacity
                .trim()
                .strip_prefix("capacity ")
                .expect("a capacity");
            (
                name.to_owned(),
                capacity.parse().expect("a numeric capacity"),
            )
        })
        .collect();
    let drawn: Vec<(String, u32)> = band
        .iter()
        .map(|(name, c, _, _)| (name.clone(), *c))
        .collect();
    assert_eq!(listed, drawn);
    // Each read form answers the capacity its band row draws.
    for (name, capacity, _, _) in &band {
        let read = crate::queueclient::read_report(Some(&lanes), name, "/sock");
        assert_eq!(read.line, capacity.to_string());
    }
    // The band's counts are the table's, whatever the badges say.
    let counts: Vec<(usize, usize)> = band.iter().map(|(_, _, h, w)| (*h, *w)).collect();
    let table: Vec<(usize, usize)> = lanes
        .iter()
        .map(|l| (l.held as usize, l.waiting as usize))
        .collect();
    assert_eq!(counts, table);
    assert_eq!(band.len(), 4, "the lane only a block reaches is drawn");
}

/// One host-readiness report as a real pass produces one — the fixture criterion 20 sends
/// across the wire. Deliberately adversarial where the document and the renderer actually
/// work: all three [`ProbeOutcome`]s (only `Ready` passes the gate, so a report that folded
/// them together would read as ready), a targeted sandbox row beside an untargeted executable
/// row (the `target` column is `skip_serializing_if`-omitted on the wire), a **multi-line**
/// reason and a **unicode/wide** one, a very long label, and a row whose reason is empty.
///
/// Shared with [`crate::doctorclient`]'s round-trip tests, so the document's own field-level
/// assertions and this cross-surface one cannot drift onto two different reports.
pub(crate) fn readiness_fixture() -> ReadinessReport {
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

/// One `validate` findings card — the fixture criterion 21 sends across the wire. Its rows
/// are worded by the config core's own accessors through the real [`crate::validate_card`],
/// over a report holding the faults each layer raises: a config language v2 error, carried
/// as its §18.1 block, and the wiring layer's own rows, worded as columns.
///
/// Deliberately adversarial where the document and the renderer actually work:
///
/// - a fault in a package file below the root, so a `(included by …)` trail crosses and
///   `subject`/`k_files` describe **two** files rather than one,
/// - that file's directory named in **wide CJK** and at length, so a row's `loc` has a
///   terminal width its `char` count does not predict — the class the column-alignment bug
///   lives in,
/// - a warning **between** two errors in source order, so the mixed sort is on the wire,
/// - a row whose fault has no one-line fix (an empty `fix`, which the renderer's `→` column is
///   omitted for) beside rows that do,
/// - a fault whose **body** quotes a wide/unicode plugin name, so the second aligned column is
///   measured over more than ASCII too,
/// - a v2 row whose multi-line §18.1 block and JSON object both cross.
///
/// Shared with [`crate::card`]'s and [`crate::validateclient`]'s tests, so the document's own
/// field-level assertions and this cross-surface one cannot drift onto two different cards.
pub(crate) fn validation_fixture() -> crate::ValidateCard {
    use afkd_lang::{ConfigError, ConfigWarning, Finding};

    // A long, wide package directory: the row it produces is the one whose `loc` measures
    // differently in cells than in chars.
    const PACKAGE_DIR: &str = "フラグメント-deployed-by-configuration-management";
    let root = std::path::PathBuf::from("/home/ops/.config/afkd/daemon.afkd");
    let package = root.with_file_name(PACKAGE_DIR).join("inner.afkd");
    let finding = |file: &std::path::Path, error| Finding {
        file: file.to_path_buf(),
        error,
    };
    let report = crate::ValidationReport {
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
            // A v2 fault, carried as its §18.1 block.
            finding(
                &package,
                ConfigError::Lang {
                    line: 9,
                    message: "unknown name \"sya\"".into(),
                    rendered: format!(
                        "{PACKAGE_DIR}/inner.afkd:9:5: error: unknown name \"sya\"\n    \
                         sya(\"München · 東京\")\n    ^^^\n  hint: did you mean \"say\"?\n"
                    ),
                    json: format!(
                        r#"{{"file":"{PACKAGE_DIR}/inner.afkd","line":9,"col":5,"severity":"error","message":"unknown name \"sya\""}}"#
                    ),
                },
            ),
        ],
        // Between the root's two errors in source order.
        warnings: vec![ConfigWarning::UnknownModel {
            agent: "lunchbox.develop".into(),
            model: "opus-4-8".into(),
            line: 9,
            suggestion: Some("claude-opus-4-8".into()),
            file: root.clone(),
        }],
        stopped_early: false,
        files: vec![root.clone(), package],
    };
    crate::validate_card(&root.display().to_string(), &report)
}
