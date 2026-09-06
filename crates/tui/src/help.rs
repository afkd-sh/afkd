//! **Pure** help-overlay legend (the `?` overlay): a [`ViewMode`] → the active-key
//! legend for the current base view (list / info / run — the run view scoped to its
//! focused [`Pane`](crate::model::Pane)).
//!
//! No TTY and **no `ratatui` types**: the legend is a plain `Vec<Hint>` (the same
//! structured [`Hint`] the footers use) the shell drops into a centered overlay
//! [`Paragraph`](ratatui::widgets::Paragraph), whitening each `Key` cell structurally and
//! padding the label column itself (no `[…]` delimiter). The *content* (each base mode
//! advertising its own keys, AC 18) is unit-tested without a terminal. Keep this in step
//! with the per-mode key tables in [`crate::shell`] and the slim per-view footers.

use crate::keys::{act, Keys};
use crate::legend::Hint;
use crate::model::{Pane, ViewMode};

/// The active-key legend for the current base `view`, one [`Hint`] per binding. The `?`
/// overlay is the *fuller* counterpart to the always-on footer hint: it lists every key
/// the current base mode binds, so help in the log view shows the log keys, help in the
/// info view shows the info keys, and so on.
///
/// While a drain is in flight the legend is the **same** per-view legend minus the rows the
/// input side refuses (`top_command` turns away start/stop/trigger/restart/reload): the
/// suppression rides `keys`, which reports a refused action as unbound, so the rows drop
/// themselves and everything still pressable — navigation, filter, output, info, peek, the
/// group folds, quit, help — stays advertised. The four sigil rows are glyph explanations,
/// not keys, and survive the drain intact.
///
/// Each pressable key is a [`Hint::Key`] the shell whitens structurally (no brackets); the
/// alignment padding lives in the renderer, not the literals. Key hints follow the overlay
/// dialog convention (ADR-0032's amendment): named keys spelled out and Title-cased
/// (`Enter`/`Space`/`Esc`/`PgUp`/`PgDn`), `Ctrl+<X>` chords with the letter uppercased,
/// bare single keys lowercase (case is semantic), arrows vim-first, and sentence-cased
/// action labels. The list-mode 🪦 orphan marker row is NOT a key — it explains what the
/// row glyph means — so it is a [`Hint::Note`], aligned in the key column but never
/// whitened, and a blank [`Hint::bare`] separates the pressable rows from those markers.
///
/// Every key glyph comes from the effective [`Keymap`](afkd_config::Keymap) through
/// [`Keys`] (keybindings slice 3). Only the composition (the `/` joiner, the two-space
/// movement gap) and the labels stay literal, so a rebind is reflected here and in the
/// footer at once. An unbound action drops its row. No label names a key in prose — the 🕸️
/// note says "restart to adopt", the *operation*, so no rebind can invalidate it.
pub(crate) fn help_lines(view: &ViewMode, flat: bool, keys: Keys<'_>) -> Vec<Hint> {
    match view {
        ViewMode::List => {
            // Flat view has no group headers, so the four group-fold rows would advertise
            // keys the model deliberately holds inert there — they are dropped rather than
            // listed, and the peek row sheds its "toggle group" half. The flat row itself
            // names the verb the key would do **next** (`Grouped view` while flat), the
            // `Tab tree`/`Tab log` precedent in `docs/tui-style.md` §7.
            let group_rows = if flat {
                Default::default()
            } else {
                [
                    keys.hint_all(act::LIST_GROUP_COLLAPSE, "Collapse group"),
                    keys.hint_all(act::LIST_GROUP_EXPAND, "Expand group"),
                    keys.hint_pair(
                        act::LIST_COLLAPSE_ALL,
                        act::LIST_EXPAND_ALL,
                        "Expand all / collapse all groups",
                    ),
                ]
            };
            let mut rows: Vec<Hint> = [
                keys.hint_move(act::LIST_UP, act::LIST_DOWN, "Move selection"),
                keys.hint_pair(act::LIST_FIRST, act::LIST_LAST, "First / last"),
                keys.hint_all(
                    act::LIST_PEEK,
                    if flat {
                        "Peek service activity"
                    } else {
                        "Toggle group / peek service activity"
                    },
                ),
            ]
            .into_iter()
            .chain(group_rows)
            .chain([
                keys.hint(
                    act::LIST_VIEW,
                    if flat {
                        "Grouped view"
                    } else {
                        "Flat view (no group headers)"
                    },
                ),
                keys.hint(act::LIST_START, "Start service"),
                keys.hint(act::LIST_STOP, "Stop service"),
                keys.hint(act::LIST_FIRE, "Trigger an idle service"),
                keys.hint(act::LIST_RESTART, "Restart service"),
                keys.hint(act::LIST_QUEUE_WIDEN, "Widen the service's queue lane"),
                keys.hint(act::LIST_QUEUE_NARROW, "Narrow the service's queue lane"),
                keys.hint(act::QUEUE_ROW_NARROW, "Narrow the queue lane at the cursor"),
                keys.hint(act::QUEUE_ROW_WIDEN, "Widen the queue lane at the cursor"),
                keys.hint(act::RELOAD, "Reload config"),
                keys.hint(act::LIST_OUTPUT, "Output"),
                keys.hint(act::LIST_INFO, "Info view"),
                keys.hint(act::LIST_FILTER, "Find (filter)"),
                keys.hint(act::LIST_FILTER_CLEAR, "Clear filter"),
                keys.hint(act::LIST_FILTER_BUSY, "Show only busy or crashed services"),
                keys.hint(act::QUIT, "Quit"),
                keys.hint(act::HELP, "Close help"),
            ])
            .flatten()
            .collect();
            // A blank separator between the pressable-key rows and the sigil rows below:
            // "keys you press" and "glyphs you'll see" must not blur together.
            rows.push(Hint::bare(""));
            rows.push(Hint::note("🪦", "Orphan (removed from config)"));
            rows.push(Hint::note("🕸️", "Stale (new config; restart to adopt)"));
            rows.push(Hint::note("🔷", "Executing now (init/run/cleanup)"));
            rows.push(Hint::note(
                "🔸",
                "Failed fires or crashed (clears on restart)",
            ));
            rows
        }
        ViewMode::Info { .. } => [
            keys.hint_all(act::INFO_BACK, "Back to list"),
            keys.hint(act::QUIT, "Quit"),
            keys.hint(act::HELP, "Close help"),
        ]
        .into_iter()
        .flatten()
        .collect(),
        // The combined run view (ADR-0071/ADR-0076): the legend is scoped to the **shown**
        // pane's nav keys — tree navigation under `Pane::Tree`, log scrolling under
        // `Pane::Log` — then the shared frame rows (`Tab` swaps the shown pane, `o`/`Esc`
        // backs out). The header row already names the service, so the legend advertises
        // keys only.
        ViewMode::Run {
            focus: Pane::Tree, ..
        } => [
            keys.hint_move(act::TREE_UP, act::TREE_DOWN, "Move cursor"),
            keys.hint_all(act::TREE_TOGGLE, "Toggle collapse / leaf output"),
            keys.hint_all(act::TREE_COLLAPSE, "Collapse / to parent"),
            keys.hint_all(act::TREE_EXPAND, "Expand / to child"),
            keys.hint_pair(
                act::TREE_COLLAPSE_ALL,
                act::TREE_EXPAND_ALL,
                "Expand all / collapse all",
            ),
            keys.hint_pair(act::TREE_FIRST, act::TREE_FRONTIER, "Top / frontier"),
            keys.hint(act::TREE_FOLLOW, "Toggle follow"),
        ]
        .into_iter()
        .chain(run_shared_rows(Pane::Tree, keys))
        .flatten()
        .collect(),
        ViewMode::Run {
            focus: Pane::Log, ..
        } => [
            keys.hint_move(act::LOG_UP, act::LOG_DOWN, "Scroll line"),
            keys.hint_pair(act::LOG_HALF_UP, act::LOG_HALF_DOWN, "Half page up / down"),
            keys.hint_pair(act::LOG_PAGE_UP, act::LOG_PAGE_DOWN, "Page up / down"),
            keys.hint_pair(act::LOG_TOP, act::LOG_BOTTOM, "Top / bottom"),
            keys.hint(act::LOG_FOLLOW, "Toggle follow"),
        ]
        .into_iter()
        .chain(run_shared_rows(Pane::Log, keys))
        .flatten()
        .collect(),
    }
}

/// The run view's frame legend tail, shared by both pane legends: the pane switch, the
/// log-scope key, then back/quit/help. Only the *shown* pane's nav rows differ, so the tail
/// lives in one place — but the two frame rows still name their destination off `focus`, the
/// way the footer's `Tab tree`/`Tab log` do (ADR-0076).
fn run_shared_rows(focus: Pane, keys: Keys<'_>) -> [Option<Hint>; 5] {
    let (switch, scope) = match focus {
        Pane::Tree => ("Show the log", "Show this node's output"),
        Pane::Log => ("Show the tree", "Scope log to node / all"),
    };
    [
        keys.hint(act::RUN_FOCUS_NEXT, switch),
        keys.hint(act::RUN_SCOPE, scope),
        keys.hint_all(act::RUN_BACK, "Back to list"),
        keys.hint(act::QUIT, "Quit"),
        keys.hint(act::HELP, "Close help"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testkit::{assert_no_literal_key_survives, keymap_of, stock, total_rebind};

    /// The legend rendered to plain text (the bracket-free `keys label` / `glyph label`
    /// projection the shell paints), joined one row per line — for substring scans over the
    /// content that stay indifferent to the exact column padding. The **flat** overview, which
    /// is what the board boots on (ADR-0066 amendment), so this is the default help screen;
    /// [`joined_grouped`] is the opt-in tree's twin.
    fn joined(view: &ViewMode) -> String {
        joined_raw(view, true, stock())
    }

    /// [`joined`] against an arbitrary keymap — the rebind tests' seam.
    fn joined_with(view: &ViewMode, keys: Keys<'_>) -> String {
        joined_raw(view, true, keys)
    }

    /// The **grouped**-overview legend (the one that carries the four group-fold rows),
    /// rendered to plain text against the stock keymap.
    fn joined_grouped(view: &ViewMode) -> String {
        joined_raw(view, false, stock())
    }

    /// [`joined_grouped`] against an arbitrary keymap.
    fn joined_grouped_with(view: &ViewMode, keys: Keys<'_>) -> String {
        joined_raw(view, false, keys)
    }

    /// The shared body: `flat` mirrors [`crate::model::DashboardModel::is_flat`], the one datum
    /// `help_lines` folds.
    fn joined_raw(view: &ViewMode, flat: bool, keys: Keys<'_>) -> String {
        help_lines(view, flat, keys)
            .iter()
            .map(|h| crate::legend::render_text(std::slice::from_ref(h)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn help_lines_list_current_mode_keys() {
        // Each base mode's legend advertises that mode's own keys (AC 18): the list
        // legend names start/stop/restart and the new g/G + reload, the log legend names
        // the scroll/paging keys, the info legend the back/quit pair. The check is a
        // substring scan over the joined legend so the exact column spacing can drift.
        let list = joined_grouped(&ViewMode::List);
        for needle in [
            "Start",
            "Stop",
            "Trigger",
            "Restart",
            "g/G",
            "Ctrl+R",
            "Esc",
            // The `o` key opens the run tree — a service's live output/activity — so the legend
            // names it "Output" (was "Run tree"), reading against `i info` as live↔static.
            "Output",
            "Info view",
            "?",
            "🪦",
            "Orphan",
            // ADR-0028 restored: a changed running service is staged, not bounced, and the
            // legend documents the 🕸️ stale marker that says "restart to adopt".
            "🕸️",
            "Stale",
            // ADR-0066: the list legend documents the collapse/expand keys it now binds —
            // the Enter/Space toggle (which folds a group *or* peeks a service's activity)
            // plus the directional `h`/`l` rows.
            "Toggle group / peek service activity",
            "peek service",
            "Collapse group",
            "Expand group",
            // The bulk-fold row (`H`/`L`) the list view now binds.
            "Expand all / collapse all groups",
            // The default-icon legend: 🔷 grows while service code runs, 🔸 once a fire failed
            // or the service crashed.
            "Executing now (init/run/cleanup)",
            "Failed fires or crashed (clears on restart)",
        ] {
            assert!(
                list.contains(needle),
                "list legend names {needle:?}: {list}"
            );
        }
        // No brackets anywhere (keys whiten structurally). The 🪦/🕸️ marker-legend
        // rows are `Note`s (aligned but never whitened); every other row is a pressable `Key`.
        assert!(
            !list.contains('['),
            "no bracket survives the legend: {list}"
        );
        // The `o` key's old "Run tree" label is fully retired in favour of "Output".
        assert!(
            !list.contains("Run tree"),
            "the o-key label is 'Output', not 'Run tree': {list}"
        );
        // Half-page paging (Ctrl+U/D) is gone from the list — the short, navigable table needs
        // only `g`/`G`; the key survives on the long, scrollable log legend below.
        assert!(
            !list.contains("Ctrl+U/D") && !list.contains("Half page"),
            "the list legend drops the half-page key: {list}"
        );
        for h in help_lines(&ViewMode::List, false, stock()) {
            match h {
                // ADR-0028: the two reconcile markers (🪦 orphan, 🕸️ stale) plus the two icon
                // notes — 🔷 executing-now and 🔸 failed-fires — are the glyph rows.
                Hint::Note { glyph, .. } => assert!(
                    glyph == "🪦" || glyph == "🕸️" || glyph == "🔷" || glyph == "🔸",
                    "a marker row is the 🪦, 🕸️, 🔷 or 🔸 note, got {glyph:?}"
                ),
                Hint::Key { .. } => {}
                // The only bare row is the empty separator between the pressable keys and the
                // sigil rows; any bare *prose* row would be a mistake.
                Hint::Bare(b) => assert!(
                    b.is_empty(),
                    "the only bare list-help row is the blank separator: {b:?}"
                ),
                // The overlay is the labelled reference surface: it groups with its own rows,
                // never with the footer's category seams.
                Hint::Break => panic!("the help legend carries no category seam"),
            }
        }
        // The blank separator sits immediately before the first `Note` (marker) row, so the
        // pressable keys and the "glyphs you'll see" rows never blur together.
        let rows = help_lines(&ViewMode::List, false, stock());
        let first_note = rows
            .iter()
            .position(|h| matches!(h, Hint::Note { .. }))
            .expect("the list legend has a marker note row");
        assert!(
            matches!(&rows[first_note - 1], Hint::Bare(b) if b.is_empty()),
            "a blank separator precedes the first marker row: {rows:?}"
        );

        let log = joined(&ViewMode::Run {
            service: "svc".into(),
            focus: Pane::Log,
        });
        for needle in [
            "Scroll",
            "Ctrl+U/D",
            "Half page",
            "PgUp/PgDn",
            "Page up",
            "Top / bottom",
            "follow",
            // The pane switch names the tree from here (the destination-naming pattern), and
            // ADR-0071 slice C's scope key toggles in place, so it keeps its either-way label.
            "Show the tree",
            "Scope log to node / all",
            "Esc",
            "?",
        ] {
            assert!(log.contains(needle), "log legend names {needle:?}: {log}");
        }
        // The log help must not carry list-only commands (it is the log mode's legend),
        // including the list-only orphan sigil legend.
        assert!(!log.contains("restart"), "log legend omits list-only keys");
        assert!(
            !log.contains("orphan"),
            "log legend omits the list-only sigil legend: {log}"
        );

        let info = joined(&ViewMode::Info {
            service: "svc".into(),
        });
        for needle in ["Back to list", "Quit", "?"] {
            assert!(
                info.contains(needle),
                "info legend names {needle:?}: {info}"
            );
        }
        assert!(
            !info.contains("orphan"),
            "info legend omits the list-only sigil legend: {info}"
        );

        // ADR-0032 (amended): named keys are spelled out and Title-cased, `Ctrl+<X>` chords
        // uppercase the letter — the old lowercase spellings are gone. Assert the new
        // spellings are present in the modes that bind them, and the old ones nowhere.
        assert!(list.contains("Ctrl+R"), "list names Ctrl+R: {list}");
        assert!(log.contains("Ctrl+U/D"), "log names Ctrl+U/D: {log}");
        assert!(
            list.contains("Enter/Space"),
            "list names Enter/Space: {list}"
        );
        assert!(list.contains("Esc"), "list names Esc: {list}");
        assert!(log.contains("PgUp/PgDn"), "log names PgUp/PgDn: {log}");
        for view in [
            ViewMode::List,
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            ViewMode::Info {
                service: "svc".into(),
            },
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Tree,
            },
        ] {
            let legend = joined_grouped(&view);
            for gone in [
                "ctrl-r",
                "ctrl-u/d",
                "esc",
                "pgup",
                "pgdn",
                "enter/spc",
                "spc",
            ] {
                assert!(
                    !legend.contains(gone),
                    "legend keeps the old lowercase key {gone:?}: {legend}"
                );
            }
            // Bare single-key cells stay lowercase (case is semantic there); the semantic
            // capitals `g/G` and `H/L` are the deliberate exception.
            for h in help_lines(&view, false, stock()) {
                if let Hint::Key { keys, .. } = &h {
                    if keys.chars().count() == 1 {
                        assert!(
                            keys.chars().all(|c| !c.is_alphabetic() || c.is_lowercase()),
                            "a bare single-key cell stays lowercase: {keys:?}"
                        );
                    }
                }
            }
        }
        // The semantic capitals — `g/G` (first/last) and `H/L` (bulk fold) — stay.
        assert!(list.contains("g/G"), "list legend keeps g/G: {list}");
        assert!(list.contains("H/L"), "list legend keeps H/L: {list}");
    }

    #[test]
    fn help_lines_tree_mode_names_the_tree_keys() {
        // AC (ADR-0071): the run view's **tree-pane** help legend advertises the tree's own
        // keys — cursor movement, the collapse toggle, the directional collapse/expand,
        // expand/collapse all, top/frontier — plus the cross-pane `Tab` switch and `o/Esc`
        // back, and omits the list-only affordances (the old node→log `o`-drill is retired).
        let tree = joined(&ViewMode::Run {
            service: "svc".into(),
            focus: Pane::Tree,
        });
        for needle in [
            "Move cursor",
            "Toggle collapse",
            "Collapse / to parent",
            "Expand / to child",
            "Expand all / collapse all",
            // The bulk-fold key advertised as the semantic capital `H/L` (shifted twin of `h`/`l`).
            "H/L",
            "Top / frontier",
            // The pane switch (ADR-0071/ADR-0076) and the whole-view back-out. Both frame
            // rows name their destination, the way the footer's `Tab log`/`s node output` do.
            "Tab",
            "Show the log",
            // ADR-0071 slice C: the log-scope key, which from the tree also shows the log.
            "Show this node's output",
            "Back to list",
            "Quit",
            "?",
        ] {
            assert!(
                tree.contains(needle),
                "tree legend names {needle:?}: {tree}"
            );
        }
        // Half-page paging (Ctrl+U/D) is gone from the tree — a short, navigable surface; the
        // key survives only on the run view's long, scrollable log pane.
        assert!(
            !tree.contains("Ctrl+U/D") && !tree.contains("Half page"),
            "the tree legend drops the half-page key: {tree}"
        );
        // The list-only sigil legend and control keys never appear in the tree legend.
        assert!(
            !tree.contains("orphan"),
            "tree legend omits the orphan sigil: {tree}"
        );
        assert!(
            !tree.contains("restart"),
            "tree legend omits list-only keys: {tree}"
        );
        // Every row is a pressable `Key` (the tree legend has no `Note` sigil rows) — and no
        // brackets survive.
        assert!(
            !tree.contains('['),
            "no bracket survives the tree legend: {tree}"
        );
        for h in help_lines(
            &ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Tree,
            },
            false,
            stock(),
        ) {
            assert!(matches!(h, Hint::Key { .. }), "key row is a Key: {h:?}");
        }
    }

    #[test]
    fn help_key_cells_have_no_spaced_slash() {
        // Multi-key joins inside a key cell stay tight (`g/G`, `i/Esc`, `k/↑  j/↓`)
        // — a spaced ` / ` there would be wrong. A spaced ` / ` inside an *action label*
        // (`first / last`, `top / bottom`, …) is wording and must survive — so the check is
        // scoped to the `Key.keys` cell, not the label.
        for view in [
            ViewMode::List,
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            for h in help_lines(&view, false, stock()) {
                if let Hint::Key { keys, .. } = &h {
                    assert!(!keys.contains(" / "), "key cell joins tightly: {keys:?}");
                }
            }
        }
        let list = joined(&ViewMode::List);
        assert!(
            list.contains("First / last"),
            "action wording survives: {list}"
        );
        let log = joined(&ViewMode::Run {
            service: "svc".into(),
            focus: Pane::Log,
        });
        assert!(
            log.contains("Top / bottom"),
            "action wording survives: {log}"
        );
    }

    #[test]
    fn every_help_legend_uses_only_canonical_key_glyphs() {
        // The help overlay is a key-hint surface like the footers, so it obeys the same
        // canonical key-glyph contract: no `ctrl-`/`enter`/`esc`/`pgup`/`pgdn` lowercase form
        // and no `[…]` bracket in a `Hint::Key` cell.
        for view in [
            ViewMode::List,
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            ViewMode::Info {
                service: "svc".into(),
            },
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Tree,
            },
        ] {
            crate::legend::assert_canonical_key_glyphs(&help_lines(&view, false, stock()));
        }
        crate::legend::assert_canonical_key_glyphs(&help_lines(
            &ViewMode::List,
            false,
            stock().quitting(true),
        ));
        // The flat legend is a different row set (the group folds drop out, the flat row
        // flips its label), so it is swept too.
        crate::legend::assert_canonical_key_glyphs(&help_lines(&ViewMode::List, true, stock()));
    }

    #[test]
    fn a_quitting_legend_keeps_every_live_row() {
        // A drain can be held for an hour by one wedged service, so the `?` overlay stays the
        // full list legend throughout — it drops only the rows the input side refuses
        // (`top_command`'s start/stop/trigger/restart/reload), and keeps everything the
        // operator can still press while they wait.
        let quitting = joined_grouped_with(&ViewMode::List, stock().quitting(true));
        for live in [
            "Move selection",
            "First / last",
            "Toggle group / peek",
            "Collapse group",
            "Expand group",
            "Expand all / collapse all groups",
            "Output",
            "Info view",
            "Find (filter)",
            "Clear filter",
            "Quit",
            "Close help",
        ] {
            assert!(
                quitting.contains(live),
                "a still-pressable row stays advertised: {live:?}: {quitting}"
            );
        }
        for gone in [
            "Start service",
            "Stop service",
            "Trigger an idle service",
            "Restart service",
            "Reload config",
        ] {
            assert!(
                !quitting.contains(gone),
                "a refused row is dropped: {gone:?}: {quitting}"
            );
        }
        // The four sigil rows explain glyphs, not keys, so a drain leaves them alone — whole,
        // clause included: the 🕸️ note names the *operation* that adopts the staged recipe, so
        // there is no promised keystroke for the drain's refusal to falsify.
        for glyph in ["🪦", "🕸️", "🔷", "🔸"] {
            assert!(
                quitting.contains(glyph),
                "the {glyph} sigil row survives the drain: {quitting}"
            );
        }
        assert!(
            quitting.contains("Stale (new config; restart to adopt)"),
            "the stale note survives the drain whole: {quitting}"
        );
    }

    #[test]
    fn a_quitting_legend_leaves_the_other_views_alone() {
        // The drain bit only ever silences the refused *list* actions: the run and info
        // legends name none of them, so their rows are byte-identical either way. (Those views
        // are unreachable during a drain — `begin_quitting` forces `List` — so this pins that
        // the shared `Keys` bit stays a no-op there rather than quietly eating a row.)
        for view in [
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Tree,
            },
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            assert_eq!(
                help_lines(&view, false, stock().quitting(true)),
                help_lines(&view, false, stock()),
                "the drain changes no row of the {view:?} legend"
            );
        }
    }

    #[test]
    fn a_rebound_key_shows_in_the_help_overlay() {
        // A `keys {}` block that moves `service_stop` off `x` moves the
        // help overlay's glyph with it — and leaves no row still advertising `x`.
        let keymap = keymap_of("keys { overview { service_stop d } }");
        let legend = joined_with(&ViewMode::List, Keys::from(&keymap));
        assert!(
            legend.contains("d Stop service"),
            "the overlay shows the bound key: {legend}"
        );
        assert!(
            !legend.contains("x Stop service"),
            "no stale glyph survives: {legend}"
        );
        for row in help_lines(&ViewMode::List, false, Keys::from(&keymap)) {
            if let Hint::Key { keys, .. } = &row {
                assert_ne!(keys, "x", "the old glyph is bound to nothing: {row:?}");
            }
        }
    }

    #[test]
    fn the_flat_legend_drops_the_group_rows_and_flips_its_own_label() {
        // While grouped the legend advertises the
        // flat view and the four group folds; on the flat board it boots on the folds are gone —
        // the model holds them inert there, and a legend must never name a dead key — the peek
        // row sheds its "toggle group" half, and the view row names the way into the tree.
        let grouped = joined_grouped(&ViewMode::List);
        assert!(grouped.contains("v Flat view (no group headers)"));
        for needle in [
            "h/← Collapse group",
            "l/→ Expand group",
            "H/L Expand all / collapse all groups",
            "Toggle group / peek service activity",
        ] {
            assert!(grouped.contains(needle), "grouped legend: {grouped}");
        }

        let flat = joined(&ViewMode::List);
        assert!(flat.contains("v Grouped view"), "flat legend: {flat}");
        assert!(
            flat.contains("Peek service activity") && !flat.contains("Toggle group"),
            "flat legend: {flat}"
        );
        for needle in ["Collapse group", "Expand group", "collapse all groups"] {
            assert!(!flat.contains(needle), "flat legend keeps {needle}: {flat}");
        }
        // Everything that still works is still advertised: the flip drops the group rows only.
        for needle in ["Start service", "Output", "Find (filter)", "Quit"] {
            assert!(flat.contains(needle), "flat legend: {flat}");
        }
    }

    #[test]
    fn a_rebound_view_key_shows_in_the_help_overlay() {
        // The legend's view row is keymap-sourced in **both** labels, so a
        // `keys {}` block that moves the action moves the glyph on the grouped and flat legends
        // alike, and the default `v` survives on neither.
        let keymap = keymap_of("keys { overview { view \"F\" } }");
        let grouped = joined_grouped_with(&ViewMode::List, Keys::from(&keymap));
        assert!(
            grouped.contains("F Flat view (no group headers)"),
            "{grouped}"
        );
        assert!(!grouped.contains("v Flat view"), "{grouped}");
        let flat = joined_with(&ViewMode::List, Keys::from(&keymap));
        assert!(flat.contains("F Grouped view"), "{flat}");
        assert!(!flat.contains("v Grouped view"), "{flat}");
    }

    #[test]
    fn the_stale_note_names_the_operation_not_a_key() {
        // The 🕸️ note explains the glyph by naming the **operation** that adopts the staged
        // recipe, not the key that performs it: `r` restarts, and adoption is a consequence
        // of the restart rather than an adopt action of its own. So the note reads the same
        // whatever `service_restart` is bound to — including not bound at all, and including
        // a drain that refuses the action outright.
        let rebound = keymap_of("keys { overview { service_restart w } }");
        let unbound = keymap_of("keys { overview { service_restart } }");
        let total = total_rebind();
        for (what, keys) in [
            ("stock", stock()),
            ("rebound to w", Keys::from(&rebound)),
            ("unbound", Keys::from(&unbound)),
            ("every action rebound", Keys::from(&total)),
            ("draining", stock().quitting(true)),
        ] {
            let legend = joined_with(&ViewMode::List, keys);
            assert!(
                legend.contains("🕸️ Stale (new config; restart to adopt)"),
                "the stale note is keymap-independent ({what}): {legend}"
            );
            assert!(
                !legend.contains("press"),
                "the stale note promises no keystroke ({what}): {legend}"
            );
        }
    }

    #[test]
    fn the_stale_note_never_sets_the_overlay_width() {
        // The overlay is sized off its widest line (`shell::render_popup`), so the note's
        // wording may only widen the popup if it is the widest row. It is not — and this is a
        // property over the *other* rows rather than a hand-copied column count, so a future
        // rewording is caught by the same assertion in both list legends (grouped and flat,
        // which are different row sets).
        for flat in [false, true] {
            let rows = help_lines(&ViewMode::List, flat, stock());
            let is_note = |h: &Hint| matches!(h, Hint::Note { glyph, .. } if glyph == "🕸️");
            let note = rows
                .iter()
                .find(|h| is_note(h))
                .map(crate::legend::hint_width)
                .expect("the list legend carries the 🕸️ note");
            let widest = rows
                .iter()
                .filter(|h| !is_note(h))
                .map(crate::legend::hint_width)
                .max()
                .expect("the list legend has other rows");
            assert!(
                note < widest,
                "the 🕸️ note ({note} cols) must not be the widest legend row \
                 ({widest} cols, flat={flat})"
            );
        }
    }

    #[test]
    fn no_help_legend_glyph_survives_a_total_rebind() {
        // Rendered against a keymap where **every** action is rebound to a
        // unique pool char, no key character in any legend may still be a hardcoded default
        // — across every `ViewMode` and the quitting variant.
        let keymap = total_rebind();
        let keys = Keys::from(&keymap);
        for view in [
            ViewMode::List,
            ViewMode::Info {
                service: "svc".into(),
            },
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Tree,
            },
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
        ] {
            assert_no_literal_key_survives(&help_lines(&view, false, keys));
        }
        assert_no_literal_key_survives(&help_lines(&ViewMode::List, false, keys.quitting(true)));
        assert_no_literal_key_survives(&help_lines(&ViewMode::List, true, keys));
    }
    #[test]
    fn the_list_legend_names_both_lane_pairs_and_tells_them_apart() {
        // The `?` overlay documents four lane keys, in two pairs that differ by *what they
        // move it from*: `+`/`-` from a service row on the lane, `h`/`l` from the lane's own
        // `Queues` row. Both pairs are unconditional (the section's keys are inert on a
        // service row, exactly as `+`/`-` are on a lane-less one — a legend advertises the
        // vocabulary, not this instant's gate), and the labels are spelled in parallel so the
        // contrast reads without cross-referencing the keys.
        for legend in [joined(&ViewMode::List), joined_grouped(&ViewMode::List)] {
            for needle in [
                "+ Widen the service's queue lane",
                "- Narrow the service's queue lane",
                "h Narrow the queue lane at the cursor",
                "l Widen the queue lane at the cursor",
            ] {
                assert!(
                    legend.contains(needle),
                    "the list legend names {needle:?}:\n{legend}"
                );
            }
        }
        // A `queues` rebind moves the glyphs the overlay teaches, and an
        // unbound verb drops its row rather than advertising an unpressable key.
        let moved = keymap_of("keys { queues { narrow \",\" ; widen \".\" } }");
        let legend = joined_with(&ViewMode::List, Keys::from(&moved));
        assert!(
            legend.contains(", Narrow the queue lane at the cursor"),
            "{legend}"
        );
        assert!(
            legend.contains(". Widen the queue lane at the cursor"),
            "{legend}"
        );
        assert!(!legend.contains("h Narrow the queue lane"), "{legend}");
        let unbound = keymap_of("keys { queues { narrow } }");
        let legend = joined_with(&ViewMode::List, Keys::from(&unbound));
        assert!(
            !legend.contains("Narrow the queue lane at the cursor"),
            "{legend}"
        );
        assert!(
            legend.contains("l Widen the queue lane at the cursor"),
            "{legend}"
        );
    }
}
