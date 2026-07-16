//! **Pure** help-overlay legend (the `?` overlay): a [`ViewMode`] → the active-key
//! legend for the current base view (list / log / info).
//!
//! No TTY and **no `ratatui` types**: the legend is a plain `Vec<&'static str>` the
//! shell drops into a centered overlay [`Paragraph`](ratatui::widgets::Paragraph), so
//! the *content* (each base mode advertising its own keys, AC 18) is unit-tested
//! without a terminal — mirroring how the footers are pure strings. Keep this in step
//! with the per-mode key tables in [`crate::shell`] and the slim per-view footers.

use crate::model::ViewMode;

/// The active-key legend for the current base `view`, one line per binding. The `?`
/// overlay is the *fuller* counterpart to the always-on footer hint: it lists every key
/// the current base mode binds, so help in the log view shows the log keys, help in the
/// info view shows the info keys, and so on.
///
/// While `quitting` (a drain in flight) the legend collapses to just `[q] quit` /
/// `[?] close help`: the drain frame owns the screen and every control key is gated
/// (`top_command` refuses them, the footer advertises none), so the help must not promise
/// keys the drain has taken away — unlike the always-on footer, which is already
/// state-gated. The base `view` is [`List`](ViewMode::List) whenever quitting
/// (`begin_quitting` forces it), so this early return leaves the Log/Info legends untouched.
pub fn help_lines(view: &ViewMode, quitting: bool) -> Vec<&'static str> {
    if quitting {
        return vec!["[q]  quit", "[?]  close help"];
    }
    // Each pressable key is wrapped in `[…]` (the shell whitens the interior); the action
    // column is re-padded per mode to the widest bracketed key cell + a two-space gap, so
    // the labels stay aligned. The list-mode `!` orphan sigil row is NOT a key — it explains
    // what the row glyph means — so it stays bare (no brackets, never whitened).
    match view {
        ViewMode::List => vec![
            "[↑/k  ↓/j]  move selection",
            "[ctrl-u/d]  half page up / down",
            "[g/G]       first / last",
            "[enter/spc] collapse/expand group",
            "[h/←]       collapse group",
            "[l/→]       expand group",
            "[E/C]       expand all / collapse all groups",
            "[s]         start service",
            "[x]         stop service (again while stopping → force-stop)",
            "[t]         trigger an idle service",
            "[r]         restart service",
            "[ctrl-r]    reload config",
            "[o]         run tree (its `o` drills into the log)",
            "[i]         info view",
            "[/]         find (filter)",
            "[esc]       clear filter",
            "[q]         quit",
            "[?]         close help",
            "!           orphan (removed from config)",
        ],
        ViewMode::Log { .. } => vec![
            "[k/↑  j/↓]   scroll line",
            "[ctrl-u/d]   half page up / down",
            "[pgup/pgdn]  page up / down",
            "[g/G]        top / bottom",
            "[f]          toggle follow",
            "[o/esc]      back to the run tree",
            "[q]          quit",
            "[?]          close help",
        ],
        ViewMode::Info { .. } => vec![
            "[i/esc]  back to list",
            "[q]      quit",
            "[?]      close help",
        ],
        ViewMode::Tree { .. } => vec![
            "[k/↑  j/↓]   move cursor",
            "[ctrl-u/d]   half page up / down",
            "[enter/spc]  toggle collapse / leaf output",
            "[h/←]        collapse / to parent",
            "[l/→]        expand / to child",
            "[o]          open output in the log view",
            "[E/C]        expand all / collapse all",
            "[g/G]        top / bottom",
            "[esc]        back to list",
            "[q]          quit",
            "[?]          close help",
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lines_list_current_mode_keys() {
        // Each base mode's legend advertises that mode's own keys (AC 18): the list
        // legend names start/stop/restart and the new g/G + reload, the log legend names
        // the scroll/paging keys, the info legend the back/quit pair. The check is a
        // substring scan over the joined legend so the exact column spacing can drift.
        let joined = |view: &ViewMode| help_lines(view, false).join("\n");

        let list = joined(&ViewMode::List);
        for needle in [
            "start",
            "stop",
            "trigger",
            "restart",
            "g/G",
            // The list now binds the half-page nav keys (ctrl-u/d), so the legend names them.
            "ctrl-u/d",
            "half page",
            "ctrl-r",
            "esc",
            "log",
            "info",
            "?",
            "!",
            "orphan",
            // ADR-0066: the list legend documents the collapse/expand keys it now binds —
            // the enter/space toggle plus the directional `h`/`l` rows.
            "collapse/expand group",
            "collapse group",
            "expand group",
            // The bulk-fold row (`E`/`C`) the list view now binds.
            "expand all / collapse all groups",
        ] {
            assert!(
                list.contains(needle),
                "list legend names {needle:?}: {list}"
            );
        }
        // The `*` stale sigil is gone (a headless reload applies a drift, never marks it), so
        // the legend documents only sigils that can actually appear (the `!` orphan one).
        assert!(!list.contains('*'), "no stale `*` sigil legend: {list}");
        assert!(
            !list.contains("stale"),
            "no `stale` word in the legend: {list}"
        );
        // Every pressable key row is now bracketed, but the `!` sigil-legend row is not a
        // key, so it stays bare (no brackets — never whitened as an affordance).
        for line in help_lines(&ViewMode::List, false) {
            if line.starts_with('!') {
                assert!(!line.contains('['), "sigil row stays bare: {line:?}");
            } else {
                assert!(line.contains('['), "key row is bracketed: {line:?}");
            }
        }

        let log = joined(&ViewMode::Log {
            service: "svc".into(),
        });
        for needle in [
            "scroll",
            "ctrl-u/d",
            "half page",
            "pgup/pgdn",
            "page",
            "top / bottom",
            "follow",
            "esc",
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
        for needle in ["back to list", "quit", "?"] {
            assert!(
                info.contains(needle),
                "info legend names {needle:?}: {info}"
            );
        }
        assert!(
            !info.contains("orphan"),
            "info legend omits the list-only sigil legend: {info}"
        );

        // ADR-0032: key-name hints are lowercase. No capitalized key name survives in any
        // mode's legend — `Ctrl`/`Esc`/`PgUp`/`PgDn`/`^U`/`^D` are all gone — while the
        // semantic `G` (distinct from `g`) is deliberately kept (the `g/G` line).
        for view in [
            ViewMode::List,
            ViewMode::Log {
                service: "svc".into(),
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            let legend = joined(&view);
            for forbidden in ["Ctrl", "Esc", "PgUp", "PgDn", "^U", "^D"] {
                assert!(
                    !legend.contains(forbidden),
                    "legend keeps {forbidden:?} capitalized: {legend}"
                );
            }
        }
        // The one semantic capital — `G` (top/bottom) — stays.
        assert!(list.contains("g/G"), "list legend keeps g/G: {list}");
    }

    #[test]
    fn help_lines_tree_mode_names_the_tree_keys() {
        // ADR-0068: the run-tree help legend advertises the tree's own keys — cursor
        // movement, the collapse toggle, the directional collapse/expand, expand/collapse
        // all, top/bottom, and back — and omits the list-only affordances.
        let tree = help_lines(
            &ViewMode::Tree {
                service: "svc".into(),
            },
            false,
        )
        .join("\n");
        for needle in [
            "move cursor",
            // The tree now binds the half-page nav keys (ctrl-u/d), so the legend names them.
            "ctrl-u/d",
            "half page",
            "toggle collapse",
            "collapse / to parent",
            "expand / to child",
            "open output in the log view",
            "expand all / collapse all",
            "top / bottom",
            "back to list",
            "quit",
            "?",
        ] {
            assert!(
                tree.contains(needle),
                "tree legend names {needle:?}: {tree}"
            );
        }
        // The list-only sigil legend and control keys never appear in the tree legend.
        assert!(
            !tree.contains("orphan"),
            "tree legend omits the orphan sigil: {tree}"
        );
        assert!(
            !tree.contains("restart"),
            "tree legend omits list-only keys: {tree}"
        );
        // Every row is a bracketed key cell (the tree legend has no bare sigil rows).
        for line in help_lines(
            &ViewMode::Tree {
                service: "svc".into(),
            },
            false,
        ) {
            assert!(line.contains('['), "key row is bracketed: {line:?}");
        }
    }

    #[test]
    fn help_key_cells_have_no_spaced_slash() {
        // Every pressable key row wraps its key in `[…]`, and multi-key joins
        // inside the brackets stay tight (`[g/G]`, `[l/esc]`, `[i/esc]`) — a spaced ` / `
        // there would be wrong. The `!` sigil row is not a key, so it stays bare. A
        // spaced ` / ` inside an *action label* (`first / last`, `top / bottom`, …) is
        // wording and must survive — so the check is scoped to the bracketed key cell (up
        // to and including the first `]`), not the whole line.
        for view in [
            ViewMode::List,
            ViewMode::Log {
                service: "svc".into(),
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            for line in help_lines(&view, false) {
                match line.split_once(']') {
                    // A key row: the key cell is `[…]` up to and including the first `]`.
                    Some((before, _)) if line.starts_with('[') => {
                        let key_cell = format!("{before}]");
                        assert!(
                            !key_cell.contains(" / "),
                            "key cell joins tightly: {line:?}"
                        );
                        assert!(
                            key_cell.contains('[') && key_cell.contains(']'),
                            "key cell is bracketed: {line:?}"
                        );
                    }
                    // The `!` orphan sigil row: not a pressable key, so it stays bare.
                    _ => assert!(!line.contains('['), "sigil row stays bare: {line:?}"),
                }
            }
        }
        let list = help_lines(&ViewMode::List, false).join("\n");
        assert!(
            list.contains("first / last"),
            "action wording survives: {list}"
        );
        let log = help_lines(
            &ViewMode::Log {
                service: "svc".into(),
            },
            false,
        )
        .join("\n");
        assert!(
            log.contains("top / bottom"),
            "action wording survives: {log}"
        );
    }

    #[test]
    fn help_lines_while_quitting_drop_the_gated_control_keys() {
        // While the daemon is draining, the legend must not promise keys the drain has
        // taken away: none of the list control/nav rows survive — only detach (`q`) and
        // closing the overlay stay live (the drain frame owns the screen). The base view is
        // `List` when quitting, but the flag wins regardless of `view`.
        let quitting = help_lines(&ViewMode::List, true).join("\n");
        for gone in [
            "start",
            "stop",
            "trigger",
            "restart",
            "ctrl-r",
            "move selection",
            "log view",
            "info view",
            "filter",
        ] {
            assert!(
                !quitting.contains(gone),
                "a drained legend must not advertise {gone:?}: {quitting}"
            );
        }
        assert!(quitting.contains("quit"), "detach stays live: {quitting}");
        assert!(
            quitting.contains("close help"),
            "closing the overlay stays live: {quitting}"
        );
    }
}
