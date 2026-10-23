//! A multi-copy service as one row. The copies (`develop.0`, `develop.1`, …) the daemon
//! reports one by one fold into their family: one row named by the base, its state,
//! counters, log and run tree read across every live copy. The model keeps one card per
//! copy; this module only derives the family's row card from them.

use std::collections::HashMap;

use afkd_engine::trace::TraceEvent;

use crate::model::{Badge, CardModel};
use crate::tracetree::TraceTree;

/// What follows a family row's name before its copy count: `develop ×3`.
pub(crate) const COPIES_MARK: &str = " ×";

/// A busy family's share of its copies, appended to its `▶ Busy` badge: `2/3`.
pub(crate) fn busy_share(busy: usize, copies: usize) -> String {
    format!("{busy}/{copies}")
}

/// How a family's live copies split across states; `None` on every ordinary card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyCount {
    /// How many copies are live. The bare anchor counts while it drains beside new copies
    /// after a reload from one to many.
    pub copies: usize,
    /// How many of them are [`Busy`](Badge::Busy).
    pub busy: usize,
    /// Each state some copy is in, with its count, most urgent first; zero counts left out.
    pub states: Vec<(Badge, usize)>,
}

impl FamilyCount {
    fn of(members: &[&CardModel]) -> Self {
        let mut badges: Vec<Badge> = members.iter().map(|c| c.badge).collect();
        badges.sort_by_key(|b| b.urgency());
        let mut states: Vec<(Badge, usize)> = Vec::new();
        for badge in badges {
            match states.last_mut() {
                Some((last, n)) if *last == badge => *n += 1,
                _ => states.push((badge, 1)),
            }
        }
        FamilyCount {
            copies: members.len(),
            busy: members.iter().filter(|c| c.badge == Badge::Busy).count(),
            states,
        }
    }
}

/// The info view's `State` row for a family: `3 copies: 2 busy, 1 idle`.
pub(crate) fn copies_breakdown(count: &FamilyCount) -> String {
    let copies = match count.copies {
        1 => "1 copy".to_string(),
        n => format!("{n} copies"),
    };
    let states: Vec<String> = count
        .states
        .iter()
        .map(|(badge, n)| format!("{n} {}", badge.label().to_lowercase()))
        .collect();
    [copies, states.join(", ")].join(": ")
}

/// Every family among `names`, as `(base, members)` in index order. A lone `develop` is not
/// one, nor a stray `develop.3` with no copy 0; an `auto` pool down to `develop.0` is.
pub(crate) fn find_families(names: &[&str]) -> Vec<(String, Vec<String>)> {
    let mut seen: Vec<String> = Vec::new();
    let mut found = Vec::new();
    for name in names {
        let Some(base) = afkd_lang::instance_base(name) else {
            continue;
        };
        let folded = afkd_lang::fold_name(base);
        if seen.contains(&folded) {
            continue;
        }
        seen.push(folded.clone());
        let members = afkd_lang::instance_family(base, names.iter().copied());
        let Some(anchor) = members.first() else {
            continue;
        };
        // The anchor is the bare base itself or its `.0`; either way it spells the base.
        let spelled = if afkd_lang::fold_name(anchor) == folded {
            anchor.clone()
        } else {
            afkd_lang::instance_base(anchor)
                .unwrap_or(anchor)
                .to_string()
        };
        found.push((spelled, members));
    }
    found
}

/// One family on the board: the row card the list renders, the live members it folds, and
/// the remap that merges their run trees.
#[derive(Debug, Clone)]
pub(crate) struct Family {
    /// The row card. Its `name` is the base, so the cursor, the collapse and peek sets and
    /// the open view key by the base and survive a mint or a retire.
    pub(crate) card: CardModel,
    /// The live members, in index order.
    pub(crate) members: Vec<String>,
    /// The member first in the board's card order: the row sits where the service's own
    /// row would.
    pub(crate) lead: String,
    pub(crate) trace: FamilyTrace,
}

impl Family {
    /// A new family `base` over `members`, its row card built from `anchor`, whose config
    /// every member shares.
    pub(crate) fn new(base: &str, members: Vec<String>, lead: String, anchor: &CardModel) -> Self {
        let mut card = CardModel::seed(base, anchor.trigger_label.clone(), anchor.confined);
        // A row card is never seeded through `DashboardModel::seed`, so it takes its anchors
        // here; the first refold replaces them with the members' own.
        card.started_at = anchor.started_at;
        card.state_entered_at = anchor.state_entered_at;
        Family {
            card,
            members,
            lead,
            trace: FamilyTrace::default(),
        }
    }

    /// The members' own cards among `cards`, in index order.
    pub(crate) fn member_cards<'a>(&self, cards: &'a [CardModel]) -> Vec<&'a CardModel> {
        self.members
            .iter()
            .filter_map(|m| cards.iter().find(|c| c.name == *m))
            .collect()
    }

    pub(crate) fn refold(&mut self, cards: &[CardModel]) {
        let members = self.member_cards(cards);
        fold_row(&mut self.card, &members);
    }

    /// Take over `member`'s log ring and run tree, so a family that forms around a service
    /// that already ran keeps what its row showed.
    pub(crate) fn adopt(&mut self, member: &CardModel) {
        self.card.log = member.log.clone();
        self.card.trace = member.trace.clone();
        self.trace.adopt(&member.name, &mut self.card.trace);
    }
}

/// Fold `members` (index order, non-empty) into the family's row card: config facts are
/// copy 0's, live facts read across the family. `last_error` and `breadcrumb` carry no
/// timestamp to compare, so the model writes them through as each event lands.
pub(crate) fn fold_row(row: &mut CardModel, members: &[&CardModel]) {
    let Some(anchor) = members.first() else {
        return;
    };
    row.trigger_label.clone_from(&anchor.trigger_label);
    row.trigger_detail.clone_from(&anchor.trigger_detail);
    row.trigger_fields.clone_from(&anchor.trigger_fields);
    row.confined = anchor.confined;
    row.group.clone_from(&anchor.group);
    row.icon.clone_from(&anchor.icon);
    row.description.clone_from(&anchor.description);
    row.queue.clone_from(&anchor.queue);
    row.queue_priority.clone_from(&anchor.queue_priority);
    row.queue_capacity = anchor.queue_capacity;
    row.is_poller = anchor.is_poller;

    let badge = members
        .iter()
        .map(|c| c.badge)
        .min_by_key(|b| b.urgency())
        .unwrap_or(anchor.badge);
    row.badge = badge;
    row.in_flight_since = members
        .iter()
        .filter(|c| c.badge == Badge::Busy)
        .filter_map(|c| c.in_flight_since)
        .min()
        .or_else(|| members.iter().filter_map(|c| c.in_flight_since).min());
    row.state_entered_at = members
        .iter()
        .filter(|c| c.badge == badge)
        .filter_map(|c| c.state_entered_at)
        .min();
    row.next_run_at = members.iter().filter_map(|c| c.next_run_at).min();
    row.last_activity_at = members.iter().filter_map(|c| c.last_activity_at).max();
    row.last_run = members
        .iter()
        .filter_map(|c| c.last_run)
        .max_by_key(|r| r.at);
    row.started_at = members.iter().filter_map(|c| c.started_at).min();

    row.runs = members.iter().map(|c| c.runs).sum();
    row.fail = members.iter().map(|c| c.fail).sum();
    row.errors = members.iter().map(|c| c.errors).sum();
    row.busy_total = members.iter().map(|c| c.busy_total).sum();
    row.ok_busy_total = members.iter().map(|c| c.ok_busy_total).sum();
    row.tokens_total = members.iter().map(|c| c.tokens_total).sum();
    row.turns_total = members.iter().map(|c| c.turns_total).sum();
    row.cost_total = members.iter().map(|c| c.cost_total).sum();

    row.faulted_since_arm = members.iter().any(|c| c.faulted_since_arm);
    row.orphan = members.iter().any(|c| c.orphan);
    row.stale = members.iter().any(|c| c.stale);
    row.poisoned = members.iter().any(|c| c.poisoned);
    row.family = Some(FamilyCount::of(members));
}

/// The parent a remapped `Opened` declares when the copy's own parent is unknown to the
/// family tree: an id no tree holds, so the node re-roots as an orphan, as it would at home.
const UNKNOWN_PARENT: u64 = u64::MAX;

/// The remap that merges the copies' run trees into one. Copies' ids collide and restart
/// when an allocator is re-minted, so the family tree numbers every node itself, aliased
/// from `(slot, copy id)`. Numbers only grow, so "greatest id is newest" holds across
/// copies; the slot tags each node, so a copy's new run abandons only its own open nodes.
#[derive(Debug, Clone, Default)]
pub(crate) struct FamilyTrace {
    /// Each live member's slot. A retired member's slot is dropped, so a copy re-minted under
    /// the same name takes a fresh one and its restarted ids never wipe the old runs.
    slots: HashMap<String, u32>,
    next_slot: u32,
    /// `(slot, the copy's id)` → the family tree's id.
    alias: HashMap<(u32, u64), u64>,
    /// The greatest id each slot has opened: the frontier a re-minted allocator falls below.
    newest: HashMap<u32, u64>,
    /// The family tree's next id. Starts at `1`, as an engine allocator does.
    next_seq: u64,
}

impl FamilyTrace {
    fn slot(&mut self, member: &str) -> u32 {
        if let Some(&slot) = self.slots.get(member) {
            return slot;
        }
        let slot = self.next_slot;
        self.next_slot += 1;
        self.slots.insert(member.to_string(), slot);
        slot
    }

    /// Adopt `member`'s own `tree`, ids unchanged, resuming the sequence past its greatest.
    fn adopt(&mut self, member: &str, tree: &mut TraceTree) {
        let slot = self.slot(member);
        tree.adopt(slot);
        for node in tree.recent(tree.len()) {
            self.alias.insert((slot, node.id), node.id);
        }
        let newest = tree.newest().unwrap_or(0);
        self.newest.insert(slot, newest);
        self.next_seq = self.next_seq.max(newest + 1);
    }

    /// The family tree's id for `member`'s node `id`, which a log line's node is rewritten to.
    pub(crate) fn node(&self, member: &str, id: u64) -> Option<u64> {
        let slot = self.slots.get(member)?;
        self.alias.get(&(*slot, id)).copied()
    }

    pub(crate) fn fold(&mut self, member: &str, event: TraceEvent, tree: &mut TraceTree) {
        let slot = self.slot(member);
        let event = match event {
            TraceEvent::Opened { mut node, at } => {
                let wire = node.id;
                let parent = node.parent.map(|p| {
                    self.alias
                        .get(&(slot, p))
                        .copied()
                        .unwrap_or(UNKNOWN_PARENT)
                });
                match self.alias.get(&(slot, wire)).copied() {
                    // An identical replay (the attach overlap) folds to the node it already is.
                    Some(seq)
                        if tree.is_replay(
                            &afkd_engine::trace::TraceNode {
                                id: seq,
                                parent,
                                ..node.clone()
                            },
                            at,
                        ) =>
                    {
                        return;
                    }
                    // An alias whose node was evicted is forgotten, and the event is new.
                    Some(seq) if tree.get(seq).is_none() => {
                        self.alias.remove(&(slot, wire));
                    }
                    // A held id opening as a different node: the copy's allocator was re-minted.
                    Some(_) => self.forget(slot, tree),
                    // So is a root at or below the copy's frontier.
                    None if node.parent.is_none()
                        && self.newest.get(&slot).is_some_and(|&n| wire <= n) =>
                    {
                        self.forget(slot, tree);
                    }
                    None => {}
                }
                // `forget` may have dropped the parent's alias along with the slot's history.
                let parent = node.parent.map(|p| {
                    self.alias
                        .get(&(slot, p))
                        .copied()
                        .unwrap_or(UNKNOWN_PARENT)
                });
                let seq = self.next_seq.max(1);
                self.next_seq = seq + 1;
                self.alias.insert((slot, wire), seq);
                let newest = self.newest.entry(slot).or_default();
                *newest = (*newest).max(wire);
                node.id = seq;
                node.parent = parent;
                TraceEvent::Opened { node, at }
            }
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            } => {
                let Some(&id) = self.alias.get(&(slot, id)) else {
                    return;
                };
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
            TraceEvent::Relabeled { id, label } => {
                let Some(&id) = self.alias.get(&(slot, id)) else {
                    return;
                };
                TraceEvent::Relabeled { id, label }
            }
        };
        tree.apply_from(slot, event);
    }

    /// Drop a re-minted slot's history from `tree` and from the remap.
    fn forget(&mut self, slot: u32, tree: &mut TraceTree) {
        tree.drop_source(slot);
        self.alias.retain(|&(s, _), _| s != slot);
        self.newest.remove(&slot);
    }

    /// `member` left the board: its open nodes settle `Unknown` and its runs stay as history,
    /// and its slot is released so a copy minted under the same name later starts afresh.
    pub(crate) fn retire(&mut self, member: &str, tree: &mut TraceTree) {
        let Some(slot) = self.slots.remove(member) else {
            return;
        };
        tree.retire_source(slot);
        self.alias.retain(|&(s, _), _| s != slot);
        self.newest.remove(&slot);
    }
}
