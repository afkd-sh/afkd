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
pub fn help_lines(view: &ViewMode) -> Vec<&'static str> {
    match view {
        ViewMode::List => vec![
            "↑/k  ↓/j   move selection",
            "g / G      first / last",
            "1–9        jump to row",
            "s          start service",
            "x          stop service",
            "r          restart service",
            "ctrl-r     reload config",
            "l          log view",
            "i          info view",
            "/          find (filter)",
            "esc        clear filter",
            "q          quit",
            "?          close help",
            "*          stale (drifted from config)",
            "!          orphan (removed from config)",
        ],
        ViewMode::Log { .. } => vec![
            "k/↑  j/↓   scroll line",
            "ctrl-u/d   half page up / down",
            "pgup/pgdn  page up / down",
            "g / G      top / bottom",
            "f          toggle follow",
            "l / esc    back to list",
            "q          quit",
            "?          close help",
        ],
        ViewMode::Info { .. } => vec![
            "i / esc    back to list",
            "q          quit",
            "?          close help",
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
        let joined = |view: &ViewMode| help_lines(view).join("\n");

        let list = joined(&ViewMode::List);
        for needle in [
            "start", "stop", "restart", "g / G", "ctrl-r", "esc", "log", "info", "?", "*", "!",
            "stale", "orphan",
        ] {
            assert!(
                list.contains(needle),
                "list legend names {needle:?}: {list}"
            );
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
        // including the list-only stale/orphan sigil legend.
        assert!(!log.contains("restart"), "log legend omits list-only keys");
        assert!(
            !log.contains("stale") && !log.contains("orphan"),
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
            !info.contains("stale") && !info.contains("orphan"),
            "info legend omits the list-only sigil legend: {info}"
        );

        // ADR-0032: key-name hints are lowercase. No capitalized key name survives in any
        // mode's legend — `Ctrl`/`Esc`/`PgUp`/`PgDn`/`^U`/`^D` are all gone — while the
        // semantic `G` (distinct from `g`) is deliberately kept (the `g / G` line).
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
        assert!(list.contains("g / G"), "list legend keeps g / G: {list}");
    }
}
