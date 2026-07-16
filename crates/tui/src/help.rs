//! **Pure** help-overlay legend (the `?` overlay): a [`ViewMode`] → the active-key
//! legend for the current base view (list / log / info).
//!
//! No TTY and **no `ratatui` types**: the legend is a plain `Vec<Hint>` (the same
//! structured [`Hint`] the footers use) the shell drops into a centered overlay
//! [`Paragraph`](ratatui::widgets::Paragraph), whitening each `Key` cell structurally and
//! padding the label column itself (no `[…]` delimiter). The *content* (each base mode
//! advertising its own keys, AC 18) is unit-tested without a terminal. Keep this in step
//! with the per-mode key tables in [`crate::shell`] and the slim per-view footers.

use crate::legend::Hint;
use crate::model::ViewMode;

/// The active-key legend for the current base `view`, one [`Hint`] per binding. The `?`
/// overlay is the *fuller* counterpart to the always-on footer hint: it lists every key
/// the current base mode binds, so help in the log view shows the log keys, help in the
/// info view shows the info keys, and so on.
///
/// While `quitting` (a drain in flight) the legend collapses to just `q quit` /
/// `? close help`: the drain frame owns the screen and every control key is gated
/// (`top_command` refuses them, the footer advertises none), so the help must not promise
/// keys the drain has taken away — unlike the always-on footer, which is already
/// state-gated. The base `view` is [`List`](ViewMode::List) whenever quitting
/// (`begin_quitting` forces it), so this early return leaves the Log/Info legends untouched.
///
/// Each pressable key is a [`Hint::Key`] the shell whitens structurally (no brackets); the
/// alignment padding lives in the renderer, not the literals. The list-mode `!` orphan
/// sigil row is NOT a key — it explains what the row glyph means — so it is a [`Hint::Note`],
/// aligned in the key column but never whitened.
pub fn help_lines(view: &ViewMode, quitting: bool) -> Vec<Hint> {
    if quitting {
        return vec![Hint::key("q", "quit"), Hint::key("?", "close help")];
    }
    match view {
        ViewMode::List => vec![
            Hint::key("↑/k  ↓/j", "move selection"),
            Hint::key("ctrl-u/d", "half page up / down"),
            Hint::key("g/G", "first / last"),
            Hint::key("enter/spc", "collapse group / peek service activity"),
            Hint::key("h/←", "collapse group"),
            Hint::key("l/→", "expand group"),
            Hint::key("E/C", "expand all / collapse all groups"),
            Hint::key("s", "start service"),
            Hint::key("x", "stop service (again while stopping → force-stop)"),
            Hint::key("t", "trigger an idle service"),
            Hint::key("r", "restart service"),
            Hint::key("ctrl-r", "reload config"),
            Hint::key("o", "run tree (its `o` drills into the log)"),
            Hint::key("i", "info view"),
            Hint::key("/", "find (filter)"),
            Hint::key("esc", "clear filter"),
            Hint::key("q", "quit"),
            Hint::key("?", "close help"),
            Hint::note("!", "orphan (removed from config)"),
            Hint::note("*", "stale (new config; press r to adopt)"),
        ],
        ViewMode::Log { .. } => vec![
            Hint::key("k/↑  j/↓", "scroll line"),
            Hint::key("ctrl-u/d", "half page up / down"),
            Hint::key("pgup/pgdn", "page up / down"),
            Hint::key("g/G", "top / bottom"),
            Hint::key("f", "toggle follow"),
            Hint::key("o/esc", "back to the run tree"),
            Hint::key("q", "quit"),
            Hint::key("?", "close help"),
        ],
        ViewMode::Info { .. } => vec![
            Hint::key("i/esc", "back to list"),
            Hint::key("q", "quit"),
            Hint::key("?", "close help"),
        ],
        ViewMode::Tree { .. } => vec![
            Hint::key("k/↑  j/↓", "move cursor"),
            Hint::key("ctrl-u/d", "half page up / down"),
            Hint::key("enter/spc", "toggle collapse / leaf output"),
            Hint::key("h/←", "collapse / to parent"),
            Hint::key("l/→", "expand / to child"),
            Hint::key("o", "open output in the log view"),
            Hint::key("E/C", "expand all / collapse all"),
            Hint::key("g/G", "top / bottom"),
            Hint::key("esc", "back to list"),
            Hint::key("q", "quit"),
            Hint::key("?", "close help"),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The legend rendered to plain text (the bracket-free `keys label` / `glyph label`
    /// projection the shell paints), joined one row per line — for substring scans over the
    /// content that stay indifferent to the exact column padding.
    fn joined(view: &ViewMode, quitting: bool) -> String {
        help_lines(view, quitting)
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
        let list = joined(&ViewMode::List, false);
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
            // ADR-0028 restored: a changed running service is staged, not bounced, and the
            // legend documents the `*` stale sigil that says "press r to adopt".
            "*",
            "stale",
            // ADR-0066: the list legend documents the collapse/expand keys it now binds —
            // the enter/space toggle (which also peeks a service's activity) plus the
            // directional `h`/`l` rows.
            "collapse group / peek service activity",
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
        // No brackets anywhere (keys whiten structurally). The `!`/`*` sigil-legend
        // rows are `Note`s (aligned but never whitened); every other row is a pressable `Key`.
        assert!(
            !list.contains('['),
            "no bracket survives the legend: {list}"
        );
        for h in help_lines(&ViewMode::List, false) {
            match h {
                // ADR-0028: the two reconcile sigils (`!` orphan, `*` stale) are the notes.
                Hint::Note { glyph, .. } => assert!(
                    glyph == "!" || glyph == "*",
                    "a sigil row is the ! or * note, got {glyph:?}"
                ),
                Hint::Key { .. } => {}
                Hint::Bare(b) => panic!("the list help has no bare prose rows: {b:?}"),
            }
        }

        let log = joined(
            &ViewMode::Log {
                service: "svc".into(),
            },
            false,
        );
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

        let info = joined(
            &ViewMode::Info {
                service: "svc".into(),
            },
            false,
        );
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
            let legend = joined(&view, false);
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
        let tree = joined(
            &ViewMode::Tree {
                service: "svc".into(),
            },
            false,
        );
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
        // Every row is a pressable `Key` (the tree legend has no `Note` sigil rows) — and no
        // brackets survive.
        assert!(
            !tree.contains('['),
            "no bracket survives the tree legend: {tree}"
        );
        for h in help_lines(
            &ViewMode::Tree {
                service: "svc".into(),
            },
            false,
        ) {
            assert!(matches!(h, Hint::Key { .. }), "key row is a Key: {h:?}");
        }
    }

    #[test]
    fn help_key_cells_have_no_spaced_slash() {
        // Multi-key joins inside a key cell stay tight (`g/G`, `i/esc`, `k/↑  j/↓`)
        // — a spaced ` / ` there would be wrong. A spaced ` / ` inside an *action label*
        // (`first / last`, `top / bottom`, …) is wording and must survive — so the check is
        // scoped to the `Key.keys` cell, not the label.
        for view in [
            ViewMode::List,
            ViewMode::Log {
                service: "svc".into(),
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            for h in help_lines(&view, false) {
                if let Hint::Key { keys, .. } = &h {
                    assert!(!keys.contains(" / "), "key cell joins tightly: {keys:?}");
                }
            }
        }
        let list = joined(&ViewMode::List, false);
        assert!(
            list.contains("first / last"),
            "action wording survives: {list}"
        );
        let log = joined(
            &ViewMode::Log {
                service: "svc".into(),
            },
            false,
        );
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
        let quitting = joined(&ViewMode::List, true);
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
