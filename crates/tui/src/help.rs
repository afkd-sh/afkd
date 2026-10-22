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
/// Every key glyph comes from the effective [`Keymap`](afkd_lang::Keymap) through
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
                keys.hint(act::LIST_RUN, "Run now"),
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
            rows.push(Hint::note("🔷", "Executing now (on_start/on_run/on_stop)"));
            rows.push(Hint::note(
                "🔸",
                "Failed runs or crashed (clears on restart)",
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
    use crate::keys::refused_while_quitting;
    use crate::keys::testkit::stock;

    /// Every base view's legend (the list's grouped and flat row sets apart), with the
    /// `flat` bit [`help_lines`] folds — the stock-keymap fixtures the goldens pin.
    fn legends() -> [(&'static str, ViewMode, bool); 5] {
        let run = |focus| ViewMode::Run {
            service: "lunchbox.デプロイ".into(),
            focus,
        };
        [
            ("grouped list", ViewMode::List, false),
            ("flat list", ViewMode::List, true),
            ("log pane", run(Pane::Log), true),
            ("tree pane", run(Pane::Tree), true),
            (
                "info",
                ViewMode::Info {
                    service: "lunchbox.デプロイ".into(),
                },
                true,
            ),
        ]
    }

    /// The legend as the overlay reads it (the bracket-free `keys label` / `glyph label`
    /// projection the shell paints), one row per line.
    fn rendered(rows: &[Hint]) -> String {
        rows.iter()
            .map(|h| crate::legend::render_text(std::slice::from_ref(h)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Each legend, literally. A legend advertises its own view's keys and no other's: the
    /// flat board drops the four group folds (the model holds them inert there) and flips the
    /// view row to name its destination; only the long log pane pages by half; both lane
    /// pairs read in parallel; key cells join tightly (`g/G`) while labels keep their spaced
    /// ` / `; the 🕸️ note names the *operation* that adopts a staged recipe, never a key.
    /// Below the pressable keys the list carries one blank separator, then the four sigil
    /// notes — glyph explanations, aligned but never whitened.
    #[test]
    fn every_legend_reads_its_golden() {
        const SIGILS: &str = "
🪦 Orphan (removed from config)
🕸️ Stale (new config; restart to adopt)
🔷 Executing now (on_start/on_run/on_stop)
🔸 Failed runs or crashed (clears on restart)";
        let grouped = "\
k/↑  j/↓ Move selection
g/G First / last
Enter/Space Toggle group / peek service activity
h/← Collapse group
l/→ Expand group
H/L Expand all / collapse all groups
v Flat view (no group headers)
s Start service
x Stop service
t Run now
r Restart service
+ Widen the service's queue lane
- Narrow the service's queue lane
h Narrow the queue lane at the cursor
l Widen the queue lane at the cursor
Ctrl+R Reload config
o Output
i Info view
/ Find (filter)
Esc Clear filter
b Show only busy or crashed services
q Quit
? Close help
";
        let flat = "\
k/↑  j/↓ Move selection
g/G First / last
Enter/Space Peek service activity
v Grouped view
s Start service
x Stop service
t Run now
r Restart service
+ Widen the service's queue lane
- Narrow the service's queue lane
h Narrow the queue lane at the cursor
l Widen the queue lane at the cursor
Ctrl+R Reload config
o Output
i Info view
/ Find (filter)
Esc Clear filter
b Show only busy or crashed services
q Quit
? Close help
";
        let log = "\
k/↑  j/↓ Scroll line
Ctrl+U/D Half page up / down
PgUp/PgDn Page up / down
g/G Top / bottom
f Toggle follow
Tab Show the tree
s Scope log to node / all
o/Esc Back to list
q Quit
? Close help";
        let tree = "\
k/↑  j/↓ Move cursor
Enter/Space Toggle collapse / leaf output
h/← Collapse / to parent
l/→ Expand / to child
H/L Expand all / collapse all
g/G Top / frontier
f Toggle follow
Tab Show the log
s Show this node's output
o/Esc Back to list
q Quit
? Close help";
        let info = "\
i/Esc Back to list
q Quit
? Close help";
        let goldens = [
            format!("{grouped}{SIGILS}"),
            format!("{flat}{SIGILS}"),
            log.to_string(),
            tree.to_string(),
            info.to_string(),
        ];
        for ((what, view, is_flat), want) in legends().into_iter().zip(goldens) {
            let rows = help_lines(&view, is_flat, stock());
            assert_eq!(rendered(&rows), want, "the {what} legend");
            // Every row is a pressable key, bar the list's blank separator and its notes.
            let kinds: String = rows
                .iter()
                .map(|h| match h {
                    Hint::Key { .. } => 'k',
                    Hint::Bare(b) if b.is_empty() => '_',
                    Hint::Note { .. } => 'n',
                    _ => '?',
                })
                .collect();
            let keys = kinds.trim_end_matches(['_', 'n']).len();
            let tail = if matches!(view, ViewMode::List) {
                "_nnnn"
            } else {
                ""
            };
            assert_eq!(
                kinds,
                format!("{}{tail}", "k".repeat(keys)),
                "the {what} rows"
            );
        }
    }

    /// A drain can be held for an hour by one wedged service, so the `?` overlay stays each
    /// view's full legend throughout and drops **only** the rows of the actions the input side
    /// refuses (ADR-0026, 2026-10-07): the sigil notes, every still-pressable key, and the run
    /// and info legends (which name no refused action) are untouched.
    #[test]
    fn a_quitting_legend_drops_only_the_refused_rows() {
        let refused: Vec<String> = act::ALL
            .iter()
            .filter(|&&action| refused_while_quitting(action))
            .filter_map(|&action| stock().primary(action))
            .collect();
        assert_eq!(refused, ["Ctrl+R"], "the drain refuses the reload alone");
        for (what, view, flat) in legends() {
            let want: Vec<Hint> = help_lines(&view, flat, stock())
                .into_iter()
                .filter(|h| !matches!(h, Hint::Key { keys, .. } if refused.contains(keys)))
                .collect();
            assert_eq!(
                help_lines(&view, flat, stock().quitting(true)),
                want,
                "the drained {what} legend"
            );
        }
    }
}
