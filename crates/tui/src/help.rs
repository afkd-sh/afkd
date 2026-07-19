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

use crate::legend::Hint;
use crate::model::{Pane, ViewMode};

/// The active-key legend for the current base `view`, one [`Hint`] per binding. The `?`
/// overlay is the *fuller* counterpart to the always-on footer hint: it lists every key
/// the current base mode binds, so help in the log view shows the log keys, help in the
/// info view shows the info keys, and so on.
///
/// While `quitting` (a drain in flight) the legend collapses to just `q Quit` /
/// `? Close help`: the drain frame owns the screen and every control key is gated
/// (`top_command` refuses them, the footer advertises none), so the help must not promise
/// keys the drain has taken away — unlike the always-on footer, which is already
/// state-gated. The base `view` is [`List`](ViewMode::List) whenever quitting
/// (`begin_quitting` forces it), so this early return leaves the Log/Info legends untouched.
///
/// Each pressable key is a [`Hint::Key`] the shell whitens structurally (no brackets); the
/// alignment padding lives in the renderer, not the literals. Key hints follow the overlay
/// dialog convention (ADR-0032's amendment): named keys spelled out and Title-cased
/// (`Enter`/`Space`/`Esc`/`PgUp`/`PgDn`), `Ctrl+<X>` chords with the letter uppercased,
/// bare single keys lowercase (case is semantic), arrows vim-first, and sentence-cased
/// action labels. The list-mode 🪦 orphan marker row is NOT a key — it explains what the
/// row glyph means — so it is a [`Hint::Note`], aligned in the key column but never
/// whitened, and a blank [`Hint::bare`] separates the pressable rows from those markers.
pub fn help_lines(view: &ViewMode, quitting: bool) -> Vec<Hint> {
    if quitting {
        return vec![Hint::key("q", "Quit"), Hint::key("?", "Close help")];
    }
    match view {
        ViewMode::List => vec![
            Hint::key("k/↑  j/↓", "Move selection"),
            Hint::key("g/G", "First / last"),
            Hint::key("Enter/Space", "Toggle group / peek service activity"),
            Hint::key("h/←", "Collapse group"),
            Hint::key("l/→", "Expand group"),
            Hint::key("H/L", "Expand all / collapse all groups"),
            Hint::key("s", "Start service"),
            Hint::key("x", "Stop service"),
            Hint::key("t", "Trigger an idle service"),
            Hint::key("r", "Restart service"),
            Hint::key("Ctrl+R", "Reload config"),
            Hint::key("o", "Output"),
            Hint::key("i", "Info view"),
            Hint::key("/", "Find (filter)"),
            Hint::key("Esc", "Clear filter"),
            Hint::key("q", "Quit"),
            Hint::key("?", "Close help"),
            // A blank separator between the pressable-key rows and the sigil rows below:
            // "keys you press" and "glyphs you'll see" must not blur together.
            Hint::bare(""),
            Hint::note("🪦", "Orphan (removed from config)"),
            Hint::note("🕸️", "Stale (new config; press r to adopt)"),
            Hint::note("🔷", "Executing now (init/run/cleanup)"),
            Hint::note("🔸", "Failed fires or crashed (clears on restart)"),
        ],
        ViewMode::Info { .. } => vec![
            Hint::key("i/Esc", "Back to list"),
            Hint::key("q", "Quit"),
            Hint::key("?", "Close help"),
        ],
        // The combined run view (ADR-0071): the legend is scoped to the **focused** pane's
        // nav keys — tree navigation under `Pane::Tree`, log scrolling under `Pane::Log` —
        // then the shared cross-pane rows (`Tab` switches focus, `o`/`Esc` backs out). The
        // header row already names the service, so the legend advertises keys only.
        ViewMode::Run {
            focus: Pane::Tree, ..
        } => vec![
            Hint::key("k/↑  j/↓", "Move cursor"),
            Hint::key("Enter/Space", "Toggle collapse / leaf output"),
            Hint::key("h/←", "Collapse / to parent"),
            Hint::key("l/→", "Expand / to child"),
            Hint::key("H/L", "Expand all / collapse all"),
            Hint::key("g/G", "Top / frontier"),
            Hint::key("f", "Toggle follow"),
            Hint::key("Tab", "Switch focus (tree / log)"),
            Hint::key("z", "Zoom pane / back to split"),
            Hint::key("s", "Scope log to node / all"),
            Hint::key("o/Esc", "Back to list"),
            Hint::key("q", "Quit"),
            Hint::key("?", "Close help"),
        ],
        ViewMode::Run {
            focus: Pane::Log, ..
        } => vec![
            Hint::key("k/↑  j/↓", "Scroll line"),
            Hint::key("Ctrl+U/D", "Half page up / down"),
            Hint::key("PgUp/PgDn", "Page up / down"),
            Hint::key("g/G", "Top / bottom"),
            Hint::key("f", "Toggle follow"),
            Hint::key("Tab", "Switch focus (tree / log)"),
            Hint::key("z", "Zoom pane / back to split"),
            Hint::key("s", "Scope log to node / all"),
            Hint::key("o/Esc", "Back to list"),
            Hint::key("q", "Quit"),
            Hint::key("?", "Close help"),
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
            // legend documents the 🕸️ stale marker that says "press r to adopt".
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
        for h in help_lines(&ViewMode::List, false) {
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
            }
        }
        // The blank separator sits immediately before the first `Note` (marker) row, so the
        // pressable keys and the "glyphs you'll see" rows never blur together.
        let rows = help_lines(&ViewMode::List, false);
        let first_note = rows
            .iter()
            .position(|h| matches!(h, Hint::Note { .. }))
            .expect("the list legend has a marker note row");
        assert!(
            matches!(&rows[first_note - 1], Hint::Bare(b) if b.is_empty()),
            "a blank separator precedes the first marker row: {rows:?}"
        );

        let log = joined(
            &ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            false,
        );
        for needle in [
            "Scroll",
            "Ctrl+U/D",
            "Half page",
            "PgUp/PgDn",
            "Page up",
            "Top / bottom",
            "follow",
            // ADR-0071 slice C: the log-pane scope key is advertised in the log legend too.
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

        let info = joined(
            &ViewMode::Info {
                service: "svc".into(),
            },
            false,
        );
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
            let legend = joined(&view, false);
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
            for h in help_lines(&view, false) {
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
        let tree = joined(
            &ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Tree,
            },
            false,
        );
        for needle in [
            "Move cursor",
            "Toggle collapse",
            "Collapse / to parent",
            "Expand / to child",
            "Expand all / collapse all",
            // The bulk-fold key advertised as the semantic capital `H/L` (shifted twin of `h`/`l`).
            "H/L",
            "Top / frontier",
            // The cross-pane focus switch (ADR-0071) and the whole-view back-out.
            "Tab",
            "Switch focus",
            // ADR-0071 slice C: the cross-pane log-scope key.
            "Scope log to node / all",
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
            for h in help_lines(&view, false) {
                if let Hint::Key { keys, .. } = &h {
                    assert!(!keys.contains(" / "), "key cell joins tightly: {keys:?}");
                }
            }
        }
        let list = joined(&ViewMode::List, false);
        assert!(
            list.contains("First / last"),
            "action wording survives: {list}"
        );
        let log = joined(
            &ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            false,
        );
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
            crate::legend::assert_canonical_key_glyphs(&help_lines(&view, false));
        }
        crate::legend::assert_canonical_key_glyphs(&help_lines(&ViewMode::List, true));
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
        assert!(quitting.contains("Quit"), "detach stays live: {quitting}");
        assert!(
            quitting.contains("Close help"),
            "closing the overlay stays live: {quitting}"
        );
    }
}
