//! Surface-parity guardrails: when two code paths render or fold the *same* datum, they
//! must not drift. Each recent trace-rendering bug had that shape — the service **peek** and
//! the run **tree** diverged on a label; the on-attach **backfill** dropped a node the live
//! stream kept — and each slipped through because every surface was tested in isolation with
//! a single-line `foo`/`bar` fixture, so the tests encoded the same blind spots as the code.
//!
//! This module is the fix: two parity assertions over **one shared, adversarial** fixture.
//! They assert the two surfaces read the *same* value, not two hand-written expected strings —
//! so a future change that reformats one surface without the other fails here.
//!
//! 1. [`peek_label_equals_tree_label_for_every_node`] — the tree row's [`node_line`] text and
//!    the [`PeekLine`] label (minus the kind glyph) are byte-identical for every node.
//! 2. [`backfilled_tree_equals_live_folded_tree`] — folding a run's events **live** and
//!    round-tripping the *same* events through the disk backfill reader yield structurally
//!    identical trees.
//!
//! The fixture ([`parity_events`]) is deliberately realistic/adversarial (multi-line and
//! unicode/long labels, an empty and a rich detail, a guard/zero-output node, an open and a
//! closed-with-cost node) — the inputs that actually break things. It lives in `app` because
//! that is where the local `afkd top` client (the real consumer of both surfaces) lives, and
//! because the backfill reader is `pub(crate)`; consolidating both assertions plus the fixture
//! in one module is the "one shared fixture, reused by both" contract.

use std::collections::BTreeMap;

use afkd_engine::log::JsonlTraceSink;
use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode, TraceSink};
use afkd_tui::tracetree::Node;
use afkd_tui::treeview::{flatten, kind_glyph, node_line, PeekLine};
use afkd_tui::{CardModel, DashboardModel, TraceTree};

use crate::tracefile::{read_trace_events, TRACE_FILE};

/// A fixed civil stamp for the fixture. Year **2026** so the `trace.jsonl` round-trip
/// (`yy` on disk, reconstructed `2000 + yy`) restores the year exactly — the backfill
/// parity below compares whole [`Node`]s, and [`Node`] includes `at`.
fn stamp() -> StampTime {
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

/// Build one [`TraceEvent::Opened`] for the fixture.
fn opened(id: u64, parent: Option<u64>, kind: NodeKind, label: &str, detail: &str) -> TraceEvent {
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

/// Build one [`TraceEvent::Closed`] for the fixture.
fn closed(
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
/// - **id4** `Agent` "builder" with a **rich detail** — the `label · detail` compose.
/// - **id5** `Guard`, empty detail, closed `Skipped`, **`out: None`** — the guard/zero-output
///   class the backfill dropped after a restart.
/// - **id6** `Agent` "reviewer", closed Ok carrying **cost/turns/tokens**.
/// - **id7** `Cmd` "tail -f log" — a **still-open** (ticking) leaf, never closed.
///
/// id1 (root) and id7 are deliberately never closed, so no rule-3/4 cascade flips them; the
/// closed nodes exercise `Ok`/`Skipped`, `Lines`/`Bytes`/`None` output, and the usage fields.
fn parity_events() -> Vec<TraceEvent> {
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

/// Fold the fixture events into a fresh [`TraceTree`].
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
        let peek = PeekLine::from_node(&node);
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
}

/// Write `events` to a `trace.jsonl` under `dir` through the **real** [`JsonlTraceSink`]
/// writer (one JSON line per event), then return the file path. Mirrors `backfill::write_run`
/// so the round-trip exercises the same writer the daemon uses.
fn write_trace_jsonl(dir: &std::path::Path, events: &[TraceEvent]) -> std::path::PathBuf {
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

/// Seed a one-card [`DashboardModel`] for `service` — the shape a cold local attach builds
/// before folding events into it, exactly as the live client and the backfill both do.
fn seed_model(service: &str) -> DashboardModel {
    let card = CardModel::seed(service.to_string(), "interval 1h", false);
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
