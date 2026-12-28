//! The pure log-view layout: a [`DashboardModel`] in the log view, a viewport height and a
//! content width in, a neutral [`LogView`] out. Each line renders as a time-only stamp, its
//! tag and the message, wrapped by display width (never truncated) under a 13-column hang,
//! with a `-- YYYY-MM-DD --` marker at the head and at each day rollover. All scroll math
//! counts physical rows, so totals depend on the width.

use afkd_engine::logclock::StampTime;
use unicode_width::UnicodeWidthChar;

use crate::keys::{act, Keys};
use crate::legend::Hint;
use crate::logring::{LogEntry, LogRing};
use crate::model::DashboardModel;
use crate::scrollbar::{scrollbar, Scrollbar};

/// The neutral log view: the visible physical rows and the scrollbar geometry, rendered as
/// the run view's log pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogView {
    /// The visible physical rows, oldest first, one per terminal row.
    pub lines: Vec<String>,
    /// The scrollbar, or `None` when everything fits.
    pub scrollbar: Option<Scrollbar>,
    /// The tree cursor node's label the pane is scoped to, or `None` for the whole log; the
    /// shell titles the pane from it.
    pub scope: Option<String>,
}

/// Lays the log view out at `viewport` rows and `content_width` columns; `None` when the
/// model is not in the log view or the service is unknown.
pub(crate) fn log_view(
    model: &DashboardModel,
    viewport: usize,
    content_width: usize,
) -> Option<LogView> {
    let card = model.log_card()?;
    let scroll = model.ui.log_scroll();

    // Resolved off the tree cursor each frame, so the pane follows the cursor.
    let scope_node = model.log_scope_node();

    let rows = expand(&card.log, content_width, scope_node);
    let total = rows.len();
    let viewport = viewport.max(1);
    let top = scroll.top_line(total, viewport);

    let lines: Vec<String> = rows[top..(top + viewport).min(total)].to_vec();

    let scrollbar = scrollbar(total, viewport, top);

    Some(LogView {
        lines,
        scrollbar,
        scope: model.log_scope_label(),
    })
}

/// The log pane's own nav-key hints for the run-view footer. `h`/`l` stay unbound: the log
/// wraps and never truncates, so it has no horizontal axis.
pub(crate) fn log_nav_hints(following: bool, keys: Keys<'_>) -> Vec<Hint> {
    let follow = if following {
        "follow ●"
    } else {
        "follow ○"
    };
    [
        scroll_hint(keys),
        keys.hint_pair(act::LOG_HALF_UP, act::LOG_HALF_DOWN, "½page"),
        keys.hint_pair(act::LOG_PAGE_UP, act::LOG_PAGE_DOWN, "page"),
        keys.hint_pair(act::LOG_TOP, act::LOG_BOTTOM, "top/bot"),
        keys.hint(act::LOG_FOLLOW, follow),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The line-scroll cell, `k/j`, with an ` or ↑↓` tail only when both keys have an
/// alternative, so a rebind that drops the arrows drops the tail.
fn scroll_hint(keys: Keys<'_>) -> Option<Hint> {
    let cell = keys.pair(act::LOG_UP, act::LOG_DOWN)?;
    let (up_alts, down_alts) = (keys.alts(act::LOG_UP), keys.alts(act::LOG_DOWN));
    let cell = if up_alts.is_empty() || down_alts.is_empty() {
        cell
    } else {
        format!("{cell} or {up_alts}{down_alts}")
    };
    Some(Hint::key(cell, "scroll"))
}

/// The continuation hang: a wrapped line resumes at column 13, under the first row's tag.
const CONT_INDENT: usize = 13;

/// The time-only stamp `HH:MM:SS.mmm`, 12 columns; the day marker carries the date.
fn stamp_hms(t: &StampTime) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        t.hour, t.minute, t.second, t.millis
    )
}

/// The `-- YYYY-MM-DD --` day marker, synthesized at render and never stored.
fn day_marker(t: &StampTime) -> String {
    format!("-- {:04}-{:02}-{:02} --", t.year, t.month, t.day)
}

/// A line's civil date, for day-rollover comparison.
pub(crate) fn civil_date(t: &StampTime) -> (i32, u8, u8) {
    (t.year, t.month, t.day)
}

/// Wraps `logical` to rows of at most `width` display columns, continuation rows under the
/// [`CONT_INDENT`] hang. Both budgets floor to one column, so a degenerate width splits
/// hard but never panics or drops a glyph. Always at least one row.
fn wrap(logical: &str, width: usize) -> Vec<String> {
    let budget_first = width.max(1);
    let budget_cont = width.saturating_sub(CONT_INDENT).max(1);
    let mut rows = Vec::new();
    let mut chars = logical.chars().peekable();
    let mut first = true;
    loop {
        let budget = if first { budget_first } else { budget_cont };
        let mut row = String::new();
        let mut used = 0;
        while let Some(&c) = chars.peek() {
            let w = UnicodeWidthChar::width(c).unwrap_or(0);
            // Break before an overflowing char, unless the row is empty: never drop it.
            if used + w > budget && used > 0 {
                break;
            }
            row.push(c);
            chars.next();
            used += w;
            if used >= budget {
                break;
            }
        }
        if first {
            rows.push(row);
            first = false;
        } else {
            rows.push(format!("{:CONT_INDENT$}{row}", ""));
        }
        if chars.peek().is_none() {
            break;
        }
    }
    rows
}

/// The rendered logical line for one entry: `HH:MM:SS.mmm [label] message`.
fn render_line(entry: &LogEntry) -> String {
    format!("{} {}", stamp_hms(&entry.stamp), entry.text)
}

/// How many physical rows `entry` occupies at `width`; the model's eviction math reads it
/// to keep the frozen anchor stable.
pub(crate) fn wrap_rows_of(entry: &LogEntry, width: usize) -> usize {
    wrap(&render_line(entry), width).len()
}

/// The entries the pane renders: the whole ring, or only `scope`'s own through the shared
/// [`node_entries`](LogRing::node_entries) filter.
fn scoped_entries(ring: &LogRing, scope: Option<u64>) -> Vec<&LogEntry> {
    match scope {
        None => ring.iter().collect(),
        Some(node) => ring.node_entries(node).collect(),
    }
}

/// The physical rows the ring occupies at `width` under `scope`: the length of [`expand`],
/// so the model's scroll math clamps against what `log_view` renders.
pub(crate) fn physical_rows(ring: &LogRing, width: usize, scope: Option<u64>) -> usize {
    expand(ring, width, scope).len()
}

/// Expands the ring into its physical rows under `scope`: a day marker before the first
/// entry and at each rollover, computed over the scoped entries, then each entry's wrapped
/// rows.
fn expand(ring: &LogRing, width: usize, scope: Option<u64>) -> Vec<String> {
    let mut rows = Vec::new();
    let mut prev_date: Option<(i32, u8, u8)> = None;
    for entry in scoped_entries(ring, scope) {
        let date = civil_date(&entry.stamp);
        if Some(date) != prev_date {
            rows.push(day_marker(&entry.stamp));
            prev_date = Some(date);
        }
        rows.extend(wrap(&render_line(entry), width));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logring::LogRing;
    use crate::logsink::LogLine;
    use crate::model::{CardModel, UiIntent, ViewMode};
    use std::time::Instant;
    use unicode_width::UnicodeWidthStr;

    /// The 13-space continuation hang [`wrap`] draws, spelled out.
    const CONT_HANG: &str = "             ";

    /// The fixed capture time all these tests stamp lines with — `17:42:09.123` on
    /// `2026-06-26`, so a rendered line reads `17:42:09.123 <text>` and the day marker
    /// is `-- 2026-06-26 --`.
    fn stamp_at(day: u8) -> StampTime {
        StampTime {
            year: 2026,
            month: 6,
            day,
            hour: 17,
            minute: 42,
            second: 9,
            millis: 123,
        }
    }

    fn stamp() -> StampTime {
        stamp_at(26)
    }

    /// The rendered physical row for a same-day line carrying `text`: the time-only
    /// stamp, one space, then `text` (all fits one row at the wide widths these use).
    fn r(text: &str) -> String {
        format!("17:42:09.123 {text}")
    }

    /// The day-26 marker row `expand` synthesizes at the log head.
    const MARK_26: &str = "-- 2026-06-26 --";

    fn model_with_log(name: &str, lines: usize) -> DashboardModel {
        let mut m = DashboardModel::seed(
            "daemon.afk",
            Instant::now(),
            vec![CardModel::seed(name, "manual", false)],
        );
        for i in 0..lines {
            push(&mut m, name, &format!("[{name}] line {i}"));
        }
        m
    }

    /// A model whose single service has a **small-capacity** log ring, so eviction is
    /// cheap to trigger in the frozen-anchor tests.
    fn model_with_small_ring(name: &str, cap: usize) -> DashboardModel {
        let mut m = DashboardModel::seed(
            "daemon.afk",
            Instant::now(),
            vec![CardModel::seed(name, "manual", false)],
        );
        m.cards[0].log = LogRing::new(cap);
        m
    }

    /// Folds one `line` into `name`'s ring via the append seam (the sole `card.log`
    /// writer), stamped at the fixed same-day instant.
    fn push(m: &mut DashboardModel, name: &str, line: &str) {
        m.apply_log(LogLine {
            service: name.into(),
            stamp: stamp(),
            line: line.into(),
            node: None,
        });
    }

    /// Opens the log for the selected service and stamps a viewport + a wide content width
    /// (so each same-day line is one unwrapped physical row and the physical-row
    /// eviction math shifts the anchor one-per-line).
    fn open_log(m: &mut DashboardModel, viewport: usize) {
        m.set_log_viewport(viewport);
        m.set_log_content_width(80);
        // Open the combined run view (ADR-0071): it lands on the log pane (ADR-0076), so the
        // log-nav intents these tests drive (`LogScrollUp`/`LogTop`/…) apply straight away.
        m.apply_intent(UiIntent::TreeOpen);
        assert!(matches!(m.ui.view(), ViewMode::Run { .. }));
        assert!(m.is_log_view(), "the run view opens on the log pane");
    }

    /// Parity (duplicated surface): the scoped log pane and the run-tree's inline body rows both
    /// fold a node's own output through the **same** [`node_entries`](LogRing::node_entries)
    /// filter, so they can't drift. Over one adversarial ring (long/wide/unicode lines on node 2,
    /// plus other-node and un-noded lines), assert `expand` scoped to node 2 folds exactly the
    /// entries `with_bodies` gathers for node 2 — one filter, two surfaces, asserted equal.
    #[test]
    fn scoped_expand_and_tree_body_fold_the_same_node_entries() {
        use crate::treeview::{with_bodies, BodyKind, TreeVisibleRow};
        use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent, TraceNode};

        // A tree: a workflow root over a `Cmd` leaf (node 2) whose body we expand.
        let mut tree = crate::tracetree::TraceTree::default();
        for (id, parent, kind, label) in [
            (1u64, None, NodeKind::Workflow, "deploy"),
            (2u64, Some(1u64), NodeKind::Cmd, "cargo build"),
        ] {
            tree.apply(TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: String::new(),
                },
                at: stamp(),
            });
        }
        tree.apply(TraceEvent::Closed {
            id: 2,
            status: NodeStatus::Ok,
            elapsed_ms: 1,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        });

        // An adversarial ring: node 2's own lines (≤ BODY_ELIDE so the tree elides nothing),
        // interleaved with a node-1 line and an un-noded line neither surface must fold in.
        let node2 = [
            "compiling — 宽字符 wide output that runs well past the pane",
            "warning: unused import at a/very/long/module/path/that/keeps/going",
            "Finished dev profile",
        ];
        let mut ring = LogRing::new(50);
        ring.push(LogEntry {
            stamp: stamp(),
            text: "container narration".into(),
            node: Some(1),
        });
        for text in node2 {
            ring.push(LogEntry {
                stamp: stamp(),
                text: text.into(),
                node: Some(2),
            });
        }
        ring.push(LogEntry {
            stamp: stamp(),
            text: "service narration".into(),
            node: None,
        });

        // Surface 1: the tree's inline body rows for node 2 (leaf body expanded).
        let expanded: std::collections::BTreeSet<u64> = [2].into_iter().collect();
        let node_rows =
            crate::treeview::flatten(&tree, &std::collections::BTreeMap::default(), None);
        // A body row belongs to the node row it follows.
        let body: Vec<String> = with_bodies(node_rows, &ring, &expanded)
            .into_iter()
            .skip_while(|row| !matches!(row, TreeVisibleRow::Node(n) if n.id == 2))
            .skip(1)
            .map_while(|row| match row {
                TreeVisibleRow::Body(b) => Some(b.kind),
                TreeVisibleRow::Node(_) => None,
            })
            .filter_map(|kind| match kind {
                BodyKind::Line(t) => Some(t),
                BodyKind::More(_) => None,
            })
            .collect();

        // Surface 2: the scoped log's node entries — the exact filter `expand` folds when scoped.
        let scoped: Vec<String> = scoped_entries(&ring, Some(2))
            .into_iter()
            .map(|e| e.text.clone())
            .collect();

        assert_eq!(
            body, scoped,
            "the tree body and the scoped log fold the identical node entries"
        );
        assert_eq!(
            body,
            node2.map(String::from).to_vec(),
            "and they are exactly node 2's own lines — no cross-node or un-noded bleed"
        );
        // The scoped physical-row render carries every one of those lines (stamped) and none of
        // the other-node / un-noded ones.
        let rows = expand(&ring, 200, Some(2)).join("\n");
        for text in node2 {
            assert!(rows.contains(text), "scoped render carries {text:?}");
        }
        assert!(
            !rows.contains("container narration") && !rows.contains("service narration"),
            "scoped render excludes other-node and un-noded lines: {rows}"
        );
    }

    /// The tree's indented lines keep their indentation in the run view's log pane: each row
    /// is the time-only stamp, one space, then the line with its leading spaces intact, and a
    /// deep line that wraps continues under the 13-column hang, so the indentation of the
    /// first row is never mistaken for a continuation's.
    #[test]
    fn an_indented_line_keeps_its_indentation_in_the_log_pane() {
        let mut m = model_with_small_ring("svc", 20);
        m.set_log_content_width(40);
        let deep = "        ✗ net.post failed: HTTP 401 — 接続が拒否されました";
        for line in ["main", "  build(\"日本\")", "    ag  Fix it…", deep] {
            push(&mut m, "svc", line);
        }
        open_log(&mut m, 20);
        let view = log_view(&m, 20, 40).expect("the log view");
        assert_eq!(
            view.lines[..4],
            [
                MARK_26.to_owned(),
                r("main"),
                r("  build(\"日本\")"),
                r("    ag  Fix it…"),
            ]
        );
        let rows = &view.lines[4..];
        assert!(
            rows.len() > 1,
            "the deep line wraps at 40 columns: {rows:?}"
        );
        assert!(
            rows[0].starts_with(&r("        ✗ net.post")),
            "the first row keeps its eight spaces after the stamp: {:?}",
            rows[0]
        );
        let mut rejoined = rows[0]["17:42:09.123 ".len()..].to_owned();
        for row in &rows[1..] {
            let rest = row.strip_prefix(CONT_HANG).unwrap_or_else(|| {
                panic!("a continuation keeps the 13-column hang: {row:?}");
            });
            assert!(!rest.starts_with(' '), "no hang beyond the 13: {row:?}");
            rejoined.push_str(rest);
        }
        assert_eq!(rejoined, deep, "no glyph is lost to the wrap");
        assert!(rows.iter().all(|row| row.width() <= 40), "{rows:?}");
    }

    /// ADR-0042: a `-- YYYY-MM-DD --` marker heads the log and marks every civil-day rollover
    /// (a one-day ring gets exactly one); each line reads as the time-only 12-column stamp,
    /// one space, then its text. The marker is never a stored entry, so once the line that
    /// opened a day evicts, the surviving head re-emits its own date.
    #[test]
    fn day_markers_head_the_log_and_every_rollover_and_survive_eviction() {
        let ring_of = |cap: usize, days: &[(u8, &str)]| {
            let mut ring = LogRing::new(cap);
            for &(day, text) in days {
                ring.push(LogEntry {
                    stamp: stamp_at(day),
                    text: text.into(),
                    node: None,
                });
            }
            ring
        };
        let mark_27 = "-- 2026-06-27 --".to_owned();
        let cases = [
            (
                "a rollover",
                ring_of(10, &[(26, "a"), (27, "b")]),
                vec![MARK_26.into(), r("a"), mark_27.clone(), r("b")],
            ),
            (
                "one day",
                ring_of(10, &[(26, "a"), (26, "[ci] 部署 ok")]),
                vec![MARK_26.into(), r("a"), r("[ci] 部署 ok")],
            ),
            (
                "the day-26 line evicted",
                ring_of(1, &[(26, "a"), (27, "b")]),
                vec![mark_27, r("b")],
            ),
        ];
        for (case, ring, want) in cases {
            assert_eq!(expand(&ring, 80, None), want, "{case}");
        }
    }

    /// ADR-0042: a long line wraps **by display width**, never truncates (no `…`): the first
    /// row budgets the whole width, each continuation hangs the fixed 13 spaces (so the
    /// leading whitespace alone tells it from a stamped row or a marker) and budgets
    /// `width - 13`. A degenerate width does a minimum-one-glyph split that never panics and
    /// never drops a glyph.
    #[test]
    fn wrap_hangs_by_display_width_and_recovers_every_glyph() {
        let mixed = "narrow 世界 and more text that surely exceeds twenty display columns";
        let long = "z".repeat(100);
        // (case, logical line, width, rows it wraps to).
        let cases = [
            ("mixed narrow and wide", mixed, 20, 8),
            ("a long run", long.as_str(), 20, 13),
            ("zero width", "世abc界", 0, 5),
            ("one column", "世abc界", 1, 5),
            ("narrower than a wide glyph", "世abc界", 3, 4),
            ("narrower than the hang", "世abc界", 12, 1),
        ];
        for (case, logical, width, n) in cases {
            let rows = wrap(logical, width);
            assert_eq!(rows.len(), n, "{case}: {rows:?}");
            let (first, cont) = rows.split_first().expect("at least one row");
            let mut recovered = first.clone();
            // A row's own text fits its budget, or is the one glyph too wide for it.
            let fits = |text: &str, budget: usize| {
                UnicodeWidthStr::width(text) <= budget.max(1) || text.chars().count() == 1
            };
            assert!(fits(first, width), "{case}: first row {first:?}");
            for row in cont {
                let text = row
                    .strip_prefix(CONT_HANG)
                    .unwrap_or_else(|| panic!("{case}: {row:?} hangs 13 spaces"));
                assert!(
                    fits(text, width.saturating_sub(CONT_INDENT)),
                    "{case}: {row:?}"
                );
                recovered.push_str(text);
            }
            assert_eq!(recovered, logical, "{case}: nothing truncated or dropped");
            assert!(
                rows.iter().all(|row| !row.contains('…')),
                "{case}: no ellipsis"
            );
        }
    }

    /// ADR-0027/0042: the window, the scrollbar and the follow tail all count **physical**
    /// rows — the head marker is one, a wrapped line its whole span — so `total` is
    /// width-coupled. The thumb's arithmetic is `scrollbar`'s; here only whether one shows
    /// and where it pins.
    #[test]
    fn the_log_window_counts_physical_rows() {
        let window = |m: &DashboardModel| log_view(m, 10, 80).expect("the log pane is open");
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10);
        // Following: 100 lines + 1 marker = 101 rows, so the last page is lines 90..=99.
        let v = window(&m);
        assert_eq!(v.lines.len(), 10);
        assert_eq!(
            (&v.lines[0], &v.lines[9]),
            (&r("[svc] line 90"), &r("[svc] line 99"))
        );
        let bar = v.scrollbar.expect("101 rows overflow 10");
        assert_eq!(
            bar.thumb_start + bar.thumb_len,
            v.lines.len(),
            "pinned to the bottom"
        );
        // Five rows up: physical 86..96, lines 85..=94 under the marker.
        for _ in 0..5 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        let v = window(&m);
        assert_eq!(
            (&v.lines[0], &v.lines[9]),
            (&r("[svc] line 85"), &r("[svc] line 94"))
        );
        // The top jump lands on the marker, thumb at row 0.
        m.apply_intent(UiIntent::LogTop);
        let v = window(&m);
        assert_eq!(v.lines[0], MARK_26);
        assert_eq!(v.scrollbar.map(|bar| bar.thumb_start), Some(0));

        // Four lines and a marker fit a 20-row pane: no scrollbar.
        let mut m = model_with_log("svc", 4);
        open_log(&mut m, 20);
        assert_eq!(log_view(&m, 20, 80).expect("open").scrollbar, None);

        // One 60-column line: a marker and one row at 200 columns, a marker and nine rows
        // (73 columns stamped: 20, then 7 per hung row) at 20.
        let mut m = model_with_log("svc", 0);
        push(&mut m, "svc", &"x".repeat(60));
        open_log(&mut m, 50);
        assert_eq!(log_view(&m, 50, 200).expect("open").lines.len(), 2);
        assert_eq!(log_view(&m, 50, 20).expect("open").lines.len(), 10);
    }

    /// The headline case, in physical-row space (ADR-0042): a frozen view keeps the *same* rows
    /// under the user's eyes while the ring evicts beneath it, clamps to the head (still
    /// frozen, never jumping to Following) once its anchor itself ages out, and a following
    /// view keeps tailing the newest page.
    #[test]
    fn a_frozen_view_holds_its_rows_across_eviction() {
        let (cap, viewport) = (10, 4);
        let lines = |range: std::ops::Range<usize>| -> Vec<String> {
            range.map(|i| r(&format!("line {i}"))).collect()
        };
        let window = |m: &DashboardModel| log_view(m, viewport, 80).expect("open").lines;

        // Below capacity a push evicts nothing, so the frozen window does not move.
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..6 {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport);
        m.apply_intent(UiIntent::LogScrollUp);
        assert_eq!(window(&m), lines(1..5));
        push(&mut m, "svc", "line 6");
        assert_eq!(window(&m), lines(1..5), "below capacity");

        // At capacity every evicting push keeps the same rows under the anchor (the head
        // marker cancels the evicted line's, so one same-day line is one row).
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..cap {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport);
        for _ in 0..3 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        assert_eq!(window(&m), lines(3..7));
        for i in cap..cap + 3 {
            push(&mut m, "svc", &format!("line {i}"));
            assert_eq!(window(&m), lines(3..7), "held after pushing line {i}");
        }
        // Three more pushes evict the anchored rows: the view clamps to the head.
        for i in cap + 3..cap + 6 {
            push(&mut m, "svc", &format!("line {i}"));
        }
        assert!(
            !m.ui.log_scroll().is_following(),
            "never jumps to Following"
        );
        assert_eq!(window(&m)[..2], [MARK_26.to_owned(), r("line 6")]);

        // A following view tails the newest page across eviction.
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..cap {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport);
        for i in cap..cap + 5 {
            push(&mut m, "svc", &format!("line {i}"));
            assert_eq!(
                window(&m),
                lines(i - 3..i + 1),
                "tails after pushing line {i}"
            );
        }
    }
}
