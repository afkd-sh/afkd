//! The folds the parity tests read a run back through, on each side of the cut: a run's events
//! into a bare [`TraceTree`], and the daemon-served backfill into a seeded [`DashboardModel`],
//! as a remote `afkd top` folds it. The daemon's tests and the clients' tests both compare
//! against them, so they live below both.

use std::path::Path;

use afkd_engine::trace::TraceEvent;
use afkd_tui::tracetree::Node;
use afkd_tui::{CardModel, DashboardModel, TraceTree};

use crate::backfill::{served_backfill_lines, RunBases};
use crate::convert::{stamp_to_engine, trace_to_engine};
use crate::paths::RUNS_LEAF;
use crate::proto::{from_line, Frame};

/// Folds the fixture events into a fresh [`TraceTree`].
#[must_use]
pub fn fold_tree(events: &[TraceEvent]) -> TraceTree {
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
#[must_use]
pub fn all_nodes(tree: &TraceTree) -> Vec<Node> {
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

/// The `trace` of the one card in `model`.
#[must_use]
pub fn card_trace<'a>(model: &'a DashboardModel, service: &str) -> &'a TraceTree {
    &model
        .cards
        .iter()
        .find(|c| c.name == service)
        .expect("card")
        .trace
}

/// The bases of a daemon whose state dir is `home`, with no live base: the kept corpus a
/// fixture writes under `<home>/runs`.
#[must_use]
pub fn kept_bases(home: &Path) -> RunBases {
    RunBases::kept(home.join(RUNS_LEAF))
}

/// Seeds an n-card [`DashboardModel`] — the shape a cold attach builds from the snapshot before
/// anything folds into it, for a fixture spanning more than one service.
#[must_use]
pub fn seed_models(services: &[&str]) -> DashboardModel {
    let cards = services
        .iter()
        .map(|name| CardModel::seed((*name).to_owned(), "interval 1h", false))
        .collect();
    DashboardModel::seed("127.0.0.1:8788", std::time::Instant::now(), cards)
}

/// Folds the **daemon-served** run backfill for `services` (each a `(name, busy)` pair, read off
/// `bases`) into a fresh model, exactly as a remote `afkd top` does:
/// [`served_backfill_lines`] → the wire → [`from_line`] → [`trace_to_engine`] → the replay
/// folds. Both served bursts are folded — the **tree** ([`Frame::Backfill`] →
/// `apply_replayed_trace`) and the **log** tail ([`Frame::BackfillLog`] → `apply_served_log`) —
/// so a loss anywhere in either round-trip shows up as a tree or ring difference. Every hop is
/// the production one.
#[must_use]
pub fn fold_served_backfill(bases: &RunBases, services: &[(&str, bool)]) -> DashboardModel {
    let names: Vec<&str> = services.iter().map(|(name, _)| *name).collect();
    let mut model = seed_models(&names);
    let targets: Vec<(String, bool)> = services
        .iter()
        .map(|(name, busy)| ((*name).to_owned(), *busy))
        .collect();
    for line in served_backfill_lines(bases, &targets) {
        match from_line::<Frame>(line.trim_end()) {
            Ok(Frame::Backfill(trace)) => {
                let (service, event) = trace_to_engine(trace);
                model.apply_replayed_trace(&service, event);
            }
            Ok(Frame::BackfillLog(bl)) => {
                model.apply_served_log(
                    &bl.service,
                    stamp_to_engine(bl.stamp),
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
