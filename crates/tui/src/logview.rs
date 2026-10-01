//! **Pure** log-view layout (ADR-0027, ADR-0042): a [`DashboardModel`] in the log
//! view (plus the current instant and the viewport height, passed as data) → a neutral
//! [`LogView`] the shell turns into `ratatui` widgets.
//!
//! No TTY, no clock, and **no `ratatui` types**: the visible-row window, the
//! `start–end/total` range, and the scrollbar thumb geometry are plain arithmetic over
//! the service's [`LogRing`](crate::logring::LogRing) and the
//! [`LogScroll`](crate::model::LogScroll) state, so the whole thing is unit-tested
//! without a terminal (mirroring [`crate::layout`] for the list view).
//!
//! Each stored line renders as a **time-only** `HH:MM:SS.mmm` stamp, its `[label]`
//! tag, and the message (ADR-0042); long lines are **wrapped by display width** (never
//! truncated), continuation rows aligned-hang (no marker) at a fixed 13-column indent;
//! and a synthesized `-- YYYY-MM-DD --` day marker heads the log and marks every civil-day
//! rollover. All scroll math counts **physical rows** — a wrapped line spans several,
//! a marker is one — so `total` is the whole-ring physical count and is width-coupled.

use std::time::Instant;

use afkd_engine::logclock::StampTime;
use unicode_width::UnicodeWidthChar;

use crate::keys::{act, Keys};
use crate::legend::Hint;
use crate::logring::{LogEntry, LogRing};
use crate::model::DashboardModel;
// The scrollbar thumb math (ADR-0027) now lives in the shared [`crate::scrollbar`]
// module the run-tree view also consumes; re-exported here so `logview::Scrollbar` (the
// `lib.rs` re-export) and this module's callers/tests resolve unchanged.
pub(crate) use crate::scrollbar::scrollbar;
pub use crate::scrollbar::Scrollbar;

/// The neutral log view: a title bar, the visible physical rows, and the scrollbar
/// geometry (ADR-0027/0042). The shell renders it as the **log pane** of the combined run
/// view (ADR-0071) — a fixed `Log` pane title over the rows + scrollbar; the split's single
/// focus-aware footer is owned by the shell ([`crate::treeview::split_footer`]), not this pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogView {
    /// The title-bar text: `afkd › N service · state · elapsed · start–end/total`. Retained
    /// on the neutral view (and validated by the builder tests' scroll math via the
    /// `start–end/total` range), but the split pane renders a fixed `Log` label — the header
    /// row already names the service.
    pub title: String,
    /// The visible physical rows (the window `[top, top+viewport)` over the expanded
    /// ring: day markers + display-width-wrapped lines). Oldest → newest, one `String`
    /// per rendered terminal row.
    pub lines: Vec<String>,
    /// The scrollbar geometry for the body chunk (ADR-0027): the thumb's offset and
    /// length in rows. `None` when everything fits (no scrollbar drawn).
    pub scrollbar: Option<Scrollbar>,
    /// The current **node scope** the log pane is filtered to (ADR-0071 slice C): the tree
    /// cursor node's [`node_line`](crate::treeview::node_line) label when scoping is on, or
    /// `None` for the whole-service log.
    pub scope: Option<String>,
}

/// Lay the log view out into a neutral [`LogView`] (ADR-0027/0042). `now` measures the
/// service's elapsed busy time for the title; `viewport` is the visible body height
/// (rows) the scroll math clamps against; `content_width` is the per-row display-width
/// budget the lines are **wrapped** to. Returns `None` when the model is not in the log
/// view or the logged service is unknown.
///
/// The ring is first expanded into its whole physical-row sequence ([`expand`]: day
/// markers + display-width-wrapped lines); every scroll quantity — `top`, the range
/// label, the scrollbar — then operates over that physical-row space, so a wrapped line
/// counts as its full span and `total` is width-coupled (a resize changes it).
pub(crate) fn log_view(
    model: &DashboardModel,
    now: Instant,
    viewport: usize,
    content_width: usize,
) -> Option<LogView> {
    let card = model.log_card()?;
    let scroll = model.ui.log_scroll();

    // The live node scope (ADR-0071 slice C): `Some(id)` filters the ring to the tree
    // cursor's own output, `None` renders the whole service. Resolved off the cursor each
    // frame, so moving the tree cursor makes the log pane follow with no extra wiring.
    let scope_node = model.log_scope_node();

    // Expand the (optionally scoped) ring into physical rows (markers + wrapped lines); all
    // the scroll math below is over this width-coupled physical sequence.
    let rows = expand(&card.log, content_width, scope_node);
    let total = rows.len();
    let viewport = viewport.max(1);
    let top = scroll.top_line(total, viewport);

    // The visible window [top, top+viewport) over the physical rows.
    let lines: Vec<String> = rows[top..(top + viewport).min(total)].to_vec();

    // 1-based inclusive physical-row range shown, e.g. `128–139/139`. An empty log
    // shows `0–0/0`.
    let (start, end) = if total == 0 {
        (0, 0)
    } else {
        (top + 1, (top + lines.len()).max(top + 1))
    };
    let range = format!("{start}–{end}/{total}");

    let elapsed = card.in_flight_since.map_or_else(
        || "—".to_string(),
        |since| format_elapsed(now.saturating_duration_since(since)),
    );

    let title = format!(
        "afkd › {} · {} · {} · {}",
        card.name,
        card.badge.label(),
        elapsed,
        range,
    );

    let scrollbar = scrollbar(total, viewport, top);

    Some(LogView {
        title,
        lines,
        scrollbar,
        scope: model.log_scope_label(),
    })
}

/// The **log pane's** own nav-key hints for the combined run-view footer (ADR-0071): line
/// scroll, half-page/page paging, top/bottom, and the `f follow ●/○` indicator (only `f`
/// whitens; the live `●`/`○` glyph stays in the label, free to change with the follow
/// state). The shared `Tab`/back/help/quit tail is appended by
/// [`crate::treeview::split_footer`] — these are only the keys that drive the *focused* log
/// pane. (`h`/`l` stay unbound: the log wraps and never truncates, so it has no horizontal axis.)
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

/// The line-scroll cell: the two primary keys paired (`k/j`), then — only when **both**
/// carry an alternative spelling — an ` or ` tail naming those alternatives (`k/j or ↑↓`).
/// The composition (the pairing, the ` or `) is presentation; every key character in it
/// comes from the keymap, so a rebind that drops the arrow aliases drops the tail with them.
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

/// The fixed continuation hang (ADR-0042): 13 spaces, no marker — an aligned hang. So a
/// wrapped line's continued text resumes at 0-based column 13 (under the first row's
/// `[label]`, where the timestamp+space ends), the aligned indent alone signalling the
/// continuation.
const CONT_HANG: &str = "             ";

/// The display width the [`CONT_HANG`] occupies (13 columns), subtracted from a
/// continuation row's content budget.
const CONT_INDENT: usize = 13;

/// The time-only stamp `HH:MM:SS.mmm` — exactly 12 display columns, milliseconds kept
/// (ADR-0042). The date is deliberately absent; the day marker carries it.
fn stamp_hms(t: &StampTime) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        t.hour, t.minute, t.second, t.millis
    )
}

/// The `-- YYYY-MM-DD --` day marker for `t`'s civil date (ADR-0042), synthesized at
/// render and never stored.
fn day_marker(t: &StampTime) -> String {
    format!("-- {:04}-{:02}-{:02} --", t.year, t.month, t.day)
}

/// A line's civil date `(year, month, day)`, for adjacent-line day-rollover comparison.
pub(crate) fn civil_date(t: &StampTime) -> (i32, u8, u8) {
    (t.year, t.month, t.day)
}

/// Wrap `logical` to physical rows of at most `width` **display columns** each
/// (ADR-0042): the first row budgets the full `width`; each continuation row hangs the
/// fixed 13-space [`CONT_HANG`] (text resumes at col 13) and budgets `width - 13`. Both
/// budgets floor to one column, so a degenerate width (narrower than the indent, or a
/// single glyph wider than the budget) does a best-effort minimum-one-column hard split
/// that **never panics and never drops a glyph**. Always returns ≥ 1 row.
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
            // Break before a char that would overflow — unless nothing is on the row
            // yet, in which case take it anyway (min-one-column split, never drop it).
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
            rows.push(format!("{CONT_HANG}{row}"));
        }
        if chars.peek().is_none() {
            break;
        }
    }
    rows
}

/// The number of physical rows `logical` wraps to at `width` — `wrap(...).len()`,
/// always ≥ 1.
fn wrap_rows(logical: &str, width: usize) -> usize {
    wrap(logical, width).len()
}

/// The rendered logical line for one ring entry: the time-only stamp, one space, then
/// the entry's text (`HH:MM:SS.mmm [label] message`).
fn render_line(entry: &LogEntry) -> String {
    format!("{} {}", stamp_hms(&entry.stamp), entry.text)
}

/// How many physical rows `entry` occupies at `width` — the model's eviction math reads
/// this to keep the frozen anchor stable across an evicting push (ADR-0042 physical-row
/// accounting). Always ≥ 1.
pub(crate) fn wrap_rows_of(entry: &LogEntry, width: usize) -> usize {
    wrap_rows(&render_line(entry), width)
}

/// The ring entries the log pane renders, oldest → newest: the whole ring when `scope` is
/// `None`, or just the entries the tree cursor node emitted when `scope` is `Some(id)`
/// (ADR-0071 slice C) — the shared [`node_entries`](LogRing::node_entries) filter the
/// run-tree body rows also fold. A scope with no own output yields an empty slice (an honest
/// `0–0/0` scoped view).
fn scoped_entries(ring: &LogRing, scope: Option<u64>) -> Vec<&LogEntry> {
    match scope {
        None => ring.iter().collect(),
        Some(node) => ring.node_entries(node).collect(),
    }
}

/// The number of physical rows the `ring` occupies at `width` under the current `scope` — the
/// leading marker, one marker per civil-day rollover, plus each entry's wrapped row span
/// (ADR-0042), computed over the scope-filtered sequence. The same count [`expand`] produces,
/// computed **without** building the row strings, so the model's scroll math
/// ([`apply_intent`](DashboardModel::apply_intent)) clamps against the physical total that
/// `log_view` renders. `0` for an empty (or empty-scoped) ring.
pub(crate) fn physical_rows(ring: &LogRing, width: usize, scope: Option<u64>) -> usize {
    let mut rows = 0;
    let mut prev_date: Option<(i32, u8, u8)> = None;
    for entry in scoped_entries(ring, scope) {
        let date = civil_date(&entry.stamp);
        if Some(date) != prev_date {
            rows += 1;
            prev_date = Some(date);
        }
        rows += wrap_rows_of(entry, width);
    }
    rows
}

/// Expand the `ring` into its physical-row sequence under the current `scope` (ADR-0042):
/// iterate the scope-filtered entries oldest → newest, and before an entry whose civil date
/// differs from the previous one push a `-- YYYY-MM-DD --` marker — which yields a **leading**
/// marker before the first entry and one at every day rollover — then push the entry's
/// display-width-wrapped rows. Markers are single physical rows (never wrapped). The markers
/// are computed over the **scoped** subsequence, so a scoped view's day markers head only the
/// dates that node's lines span. The result is the exact row sequence the scroll math (window,
/// range, scrollbar) counts over.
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

/// Format the elapsed busy time `MM:SS` (matching the list view's `when` cell style).
fn format_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 3600 {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    } else {
        format!(
            "{:02}:{:02}:{:02}",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testkit::{assert_no_literal_key_survives, keymap_of, stock, total_rebind};
    use crate::logring::LogRing;
    use crate::logsink::LogLine;
    use crate::model::{CardModel, UiIntent, ViewMode};
    use afkd_engine::log::LogStream;
    use unicode_width::UnicodeWidthStr;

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
            "afkd.conf",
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
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(name, "manual", false)],
        );
        m.cards[0].log = LogRing::new(cap);
        m
    }

    /// Fold one `line` into `name`'s ring via the append seam (the sole `card.log`
    /// writer), stamped at the fixed same-day instant.
    fn push(m: &mut DashboardModel, name: &str, line: &str) {
        m.apply_log(LogLine {
            service: name.into(),
            stream: LogStream::Stdout,
            stamp: stamp(),
            line: line.into(),
            node: None,
        });
    }

    /// Open the log for the selected service and stamp a viewport + a wide content width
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

    // ---- ADR-0042 pure render helpers ---------------------------------------

    /// The TUI stamp is time-only `HH:MM:SS.mmm`, exactly 12 display columns, with
    /// no date segment (the day marker carries the date instead).
    #[test]
    fn stamp_is_time_only_twelve_columns() {
        let s = stamp_hms(&stamp());
        assert_eq!(s, "17:42:09.123");
        assert_eq!(UnicodeWidthStr::width(s.as_str()), 12);
        assert!(!s.contains("2026") && !s.contains("260626"), "no date: {s}");
    }

    /// `expand` synthesizes a `-- YYYY-MM-DD --` marker before the first line **and**
    /// at every civil-day rollover; a single-day ring gets exactly one (top) marker.
    #[test]
    fn day_marker_heads_the_log_and_marks_each_rollover() {
        let mut ring = LogRing::new(10);
        ring.push(LogEntry {
            stamp: stamp_at(26),
            text: "a".into(),
            node: None,
        });
        ring.push(LogEntry {
            stamp: stamp_at(27),
            text: "b".into(),
            node: None,
        });
        let rows = expand(&ring, 80, None);
        assert_eq!(rows[0], MARK_26);
        assert_eq!(rows[1], r("a"));
        assert_eq!(rows[2], "-- 2026-06-27 --");
        assert_eq!(rows[3], r("b"));

        // A single-day ring renders exactly one marker, at the top.
        let mut same = LogRing::new(10);
        same.push(LogEntry {
            stamp: stamp_at(26),
            text: "a".into(),
            node: None,
        });
        same.push(LogEntry {
            stamp: stamp_at(26),
            text: "b".into(),
            node: None,
        });
        let rows = expand(&same, 80, None);
        assert_eq!(rows, vec![MARK_26.to_string(), r("a"), r("b")]);
    }

    /// After the line that originated a boundary marker is evicted, `expand` still
    /// heads the surviving front with a marker carrying its date — the marker is never a
    /// stored ring entry, so it re-emits at the head instead of ageing out.
    #[test]
    fn head_marker_re_emits_after_the_boundary_line_evicts() {
        // Capacity 1: pushing the day-27 line evicts the day-26 line.
        let mut ring = LogRing::new(1);
        ring.push(LogEntry {
            stamp: stamp_at(26),
            text: "a".into(),
            node: None,
        });
        ring.push(LogEntry {
            stamp: stamp_at(27),
            text: "b".into(),
            node: None,
        });
        let rows = expand(&ring, 80, None);
        assert_eq!(rows[0], "-- 2026-06-27 --");
        assert_eq!(rows[1], r("b"));
        // No stored entry is ever a marker string.
        assert!(ring.iter().all(|e| !e.text.starts_with("-- ")));
    }

    /// A line mixing narrow + EAW-wide glyphs longer than the width wraps into rows
    /// each ≤ the budget *by display width*, each continuation aligned-hangs (no marker) at
    /// the fixed 13-column indent (text resumes at col 13, budget `width - 13`), and
    /// concatenating the stripped rows recovers the full text (nothing truncated).
    #[test]
    fn wraps_by_display_width_with_the_aligned_hang() {
        let width = 20;
        let logical = "narrow 世界 and more text that surely exceeds twenty display columns";
        let rows = wrap(logical, width);
        assert!(rows.len() > 1, "a long line wraps: {rows:?}");
        assert!(UnicodeWidthStr::width(rows[0].as_str()) <= width);
        for cont in &rows[1..] {
            assert!(
                cont.starts_with(CONT_HANG),
                "continuation aligned-hangs: {cont:?}"
            );
            // The hang is 13 spaces — no marker — and text resumes at 0-based col 13.
            assert_eq!(&cont[..CONT_INDENT], "             ");
            // No continuation marker of any kind, and the char at col 13 is not `|`.
            assert!(!cont.contains("|>"), "no `|>` marker: {cont:?}");
            assert!(
                !cont.contains('↳') && !cont.contains('⋮'),
                "no unicode marker: {cont:?}"
            );
            assert_ne!(&cont[CONT_INDENT..CONT_INDENT + 1], "|", "no `|` at col 13");
            assert!(
                UnicodeWidthStr::width(cont.as_str()) <= width,
                "row ≤ width: {cont:?}"
            );
            // The continuation content honours the `width - 13` budget.
            let remainder = cont.strip_prefix(CONT_HANG).unwrap();
            assert!(
                UnicodeWidthStr::width(remainder) <= width - CONT_INDENT,
                "content ≤ width - 13: {cont:?}"
            );
        }
        let mut recovered = rows[0].clone();
        for cont in &rows[1..] {
            recovered.push_str(cont.strip_prefix(CONT_HANG).unwrap());
        }
        assert_eq!(recovered, logical, "nothing truncated");
    }

    /// A degenerate width (narrower than the 13-column indent, or a single glyph
    /// wider than the budget) does a minimum-one-column split that neither panics nor
    /// drops a glyph, always returning ≥ 1 row.
    #[test]
    fn degenerate_wrap_never_panics_or_drops_a_glyph() {
        for width in [0usize, 1, 3, 12] {
            let logical = "世abc界"; // wide + narrow mix
            let rows = wrap(logical, width);
            assert!(!rows.is_empty(), "≥ 1 row at width {width}");
            let mut recovered = rows[0].clone();
            for cont in &rows[1..] {
                recovered.push_str(cont.strip_prefix(CONT_HANG).unwrap_or(cont));
            }
            assert_eq!(recovered, logical, "no glyph lost at width {width}");
        }
    }

    /// A long line renders with **no** `…` and full recoverability — truncation is
    /// gone from the render path.
    #[test]
    fn long_lines_wrap_with_no_ellipsis_and_full_recovery() {
        let long = "z".repeat(100);
        let rows = wrap(&long, 20);
        assert!(rows.iter().all(|row| !row.contains('…')), "no ellipsis");
        let mut recovered = rows[0].clone();
        for cont in &rows[1..] {
            recovered.push_str(cont.strip_prefix(CONT_HANG).unwrap());
        }
        assert_eq!(recovered, long);
    }

    /// With the marker gone, a continuation row is still unambiguously identifiable —
    /// the format is timestamp-led, so a first row leads with an `HH:MM:SS` digit, a day
    /// marker with `-- `, and a continuation with the 13-space aligned hang. The leading
    /// whitespace alone tells the three row kinds apart.
    #[test]
    fn continuation_is_distinguishable_by_leading_whitespace() {
        let mut ring = LogRing::new(10);
        ring.push(LogEntry {
            stamp: stamp_at(26),
            text: "a long same-day line that surely wraps past twenty display columns".into(),
            node: None,
        });
        let rows = expand(&ring, 20, None);
        assert!(rows.len() > 2, "the long line wraps: {rows:?}");
        // Row 0 is the day marker, row 1 the timestamp-led first row of the wrapped line.
        assert!(rows[0].starts_with("-- "), "day marker: {:?}", rows[0]);
        assert!(
            rows[1].starts_with(|c: char| c.is_ascii_digit()),
            "first row is timestamp-led: {:?}",
            rows[1]
        );
        // Every continuation row leads with a space, and never a digit or `-`, so the
        // leading whitespace distinguishes it from a first row or a day marker.
        for cont in &rows[2..] {
            assert!(
                cont.starts_with(' '),
                "continuation leads with space: {cont:?}"
            );
            assert!(
                !cont.starts_with(|c: char| c.is_ascii_digit() || c == '-'),
                "not a first row or marker: {cont:?}"
            );
        }
    }

    // ---- ADR-0027/0042 layout + physical-row scroll -------------------------

    /// Outside the run view there is no logged service, so `log_view` lays nothing out.
    #[test]
    fn no_log_view_yields_none() {
        let m = model_with_log("svc", 3);
        // Still in the list view → no log layout.
        assert!(log_view(&m, m.started, 10, 70).is_none());
    }

    /// ADR-0071 slice C: the neutral [`LogView`] carries the current scope label — the
    /// shell paints it as the pane title (`Log · <node>` vs `Log · all`). `None` unscoped,
    /// `Some(node_line)` when scoped to the tree cursor's node.
    #[test]
    fn scope_field_carries_the_cursor_node_label() {
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = model_with_log("svc", 0);
        // Fold a one-node tree so the run-view cursor has a node to scope to.
        m.apply_trace(
            "svc",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "cargo build --workspace".into(),
                    detail: String::new(),
                },
                at: stamp(),
            },
        );
        m.set_log_viewport(10);
        m.set_log_content_width(80);
        m.apply_intent(UiIntent::TreeOpen); // run view, cursor on node 1
        assert_eq!(
            log_view(&m, m.started, 10, 80).unwrap().scope,
            None,
            "unscoped → no scope label"
        );
        m.apply_intent(UiIntent::RunScopeToggle); // scope to the cursor node
        assert_eq!(
            log_view(&m, m.started, 10, 80).unwrap().scope.as_deref(),
            Some("cargo build --workspace"),
            "scoped → the cursor node's node_line",
        );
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
        let node_rows = crate::treeview::flatten(&tree, &Default::default(), None);
        let body: Vec<String> = with_bodies(node_rows, &ring, &expanded)
            .into_iter()
            .filter_map(|row| match row {
                TreeVisibleRow::Body(b) if b.node == 2 => match b.kind {
                    BodyKind::Line(t) => Some(t),
                    BodyKind::More(_) => None,
                },
                _ => None,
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

    #[test]
    fn title_carries_service_state_and_line_range() {
        let mut m = model_with_log("deploy_stage", 5);
        open_log(&mut m, 10);
        let v = log_view(&m, m.started, 10, 70).unwrap();
        assert!(v.title.contains("afkd › deploy_stage"));
        assert!(v.title.contains("Starting")); // freshly seeded, not yet armed
                                               // 5 lines + 1 head marker = 6 physical rows, all fit → range 1–6/6.
        assert!(v.title.contains("1–6/6"), "got {:?}", v.title);
        // The head marker leads the visible window.
        assert_eq!(v.lines.first().unwrap(), MARK_26);
    }

    /// With a marker present the scroll math counts physical rows — a following
    /// window over 100 lines + 1 head marker (101 physical) tails the newest rows.
    #[test]
    fn following_shows_the_last_page() {
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10); // fresh log starts following
        let v = log_view(&m, m.started, 10, 80).unwrap();
        // 100 lines + 1 head marker = 101 physical rows; following tails the last 10.
        assert!(v.title.contains("92–101/101"), "got {:?}", v.title);
        assert_eq!(v.lines.len(), 10);
        assert_eq!(v.lines.first().unwrap(), &r("[svc] line 90"));
        assert_eq!(v.lines.last().unwrap(), &r("[svc] line 99"));
    }

    #[test]
    fn scrolling_up_moves_the_window_and_shows_a_scrollbar() {
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10);
        // Scroll up 5 rows off the bottom.
        for _ in 0..5 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        let v = log_view(&m, m.started, 10, 80).unwrap();
        // top was 91 (following over 101 physical), now 86 → range 87–96/101.
        assert!(v.title.contains("87–96/101"), "got {:?}", v.title);
        let bar = v
            .scrollbar
            .expect("a scrollbar shows when not everything fits");
        assert_eq!(bar.track_len, 10);
        assert!(bar.thumb_len >= 1 && bar.thumb_len < bar.track_len);
    }

    #[test]
    fn everything_fitting_draws_no_scrollbar() {
        let mut m = model_with_log("svc", 4);
        open_log(&mut m, 20);
        // 4 lines + 1 marker = 5 physical rows ≤ viewport 20 → no scrollbar.
        let v = log_view(&m, m.started, 20, 80).unwrap();
        assert!(v.scrollbar.is_none());
    }

    #[test]
    fn top_jump_pins_to_the_first_line() {
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10);
        m.apply_intent(UiIntent::LogTop);
        let v = log_view(&m, m.started, 10, 80).unwrap();
        assert!(v.title.contains("1–10/101"), "got {:?}", v.title);
        assert_eq!(
            v.lines.first().unwrap(),
            MARK_26,
            "the head marker is on top"
        );
        let bar = v.scrollbar.unwrap();
        assert_eq!(bar.thumb_start, 0, "thumb at the very top");
    }

    /// The physical-row count is width-coupled — a single long line wraps into more
    /// rows at a narrow width, so `total` (and the scrollbar) grow when the width shrinks.
    #[test]
    fn total_is_width_coupled_via_wrapping() {
        let mut m = model_with_log("svc", 0);
        push(&mut m, "svc", &"x".repeat(60));
        open_log(&mut m, 50);
        // Wide: the line fits one row → marker + 1 line = 2 physical rows.
        let wide = log_view(&m, m.started, 50, 200).unwrap();
        assert_eq!(wide.lines.len(), 2);
        assert!(wide.title.contains("/2"), "got {:?}", wide.title);
        // Narrow: the same line wraps into several rows → strictly more physical rows.
        let narrow = log_view(&m, m.started, 50, 20).unwrap();
        assert!(
            narrow.lines.len() > wide.lines.len(),
            "narrower width wraps into more rows: {} vs {}",
            narrow.lines.len(),
            wide.lines.len()
        );
    }

    #[test]
    fn log_nav_hints_name_the_scroll_keys_and_the_follow_indicator() {
        // ADR-0071: the log pane's nav hints (folded into the split footer by
        // `treeview::split_footer`) name the scroll/paging keys and the live `f ●/○` follow
        // indicator, bracket-free (keys whiten structurally).
        let ft = crate::legend::render_text(&log_nav_hints(true, stock()));
        assert!(!ft.contains('['), "no brackets survive: {ft:?}");
        assert!(ft.contains("scroll"));
        assert!(ft.contains("g/G top/bot"), "got {ft:?}");
        // The scroll legend leads with `k/j` (not the old `i/j` — the headline bug fix half).
        assert!(ft.contains("k/j"), "got {ft:?}");
        assert!(!ft.contains("i/j"), "got {ft:?}");
        // The paging keys use the canonical Title-case glyphs; the old caret form is gone.
        assert!(ft.contains("Ctrl+U/D"), "got {ft:?}");
        assert!(ft.contains("PgUp/PgDn"), "got {ft:?}");
        assert!(!ft.contains("^U"), "got {ft:?}");
        // Hints are two-space separated — no `·` sub-group separator, no 3-space run.
        assert!(!ft.contains(" · "), "got {ft:?}");
        assert!(!ft.contains("   "), "got {ft:?}");
        // Only `f` is the key — it whitens, the live `●`/`○` glyph stays in the label.
        assert!(ft.contains("f follow ●"), "following → lit: {ft:?}");
        assert!(
            crate::legend::render_text(&log_nav_hints(false, stock())).contains("f follow ○"),
            "not following → unlit",
        );
    }

    #[test]
    fn a_rebound_log_key_shows_in_the_nav_hints() {
        // The paired cells track a rebind — including the composed
        // scroll cell, whose ` or ` tail names the *alternative* spellings. Dropping the
        // arrow aliases (binding `up`/`down` to one chord each) drops the tail with them,
        // rather than leaving a bare ` or `.
        let keymap = keymap_of("keys { output { log { half_up [ \"v\" ]; up [ \"e\", \"up\" ]; down [ \"n\", \"down\" ] } } }");
        let hints = crate::legend::render_text(&log_nav_hints(true, Keys::from(&keymap)));
        assert!(
            hints.starts_with("e/n or ↑↓ scroll"),
            "the scroll cell is composed from the bound keys: {hints}"
        );
        assert!(
            hints.contains("v/Ctrl+D ½page"),
            "a pair whose halves differ in modifier keeps both spellings: {hints}"
        );
        assert!(
            !hints.contains("k/j") && !hints.contains("Ctrl+U/D"),
            "no stale glyph survives: {hints}"
        );
        // Both alternatives gone ⇒ no ` or ` tail at all.
        let bare = keymap_of("keys { output { log { up [ \"e\" ]; down [ \"n\" ] } } }");
        let hints = crate::legend::render_text(&log_nav_hints(true, Keys::from(&bare)));
        assert!(
            hints.starts_with("e/n scroll"),
            "an alias-free rebind drops the ` or ` tail: {hints}"
        );
    }

    #[test]
    fn no_log_nav_hint_glyph_survives_a_total_rebind() {
        // Under a total rebind no key character in the nav hints may
        // still be a hardcoded default, in either follow state.
        let keymap = total_rebind();
        for following in [false, true] {
            assert_no_literal_key_survives(&log_nav_hints(following, Keys::from(&keymap)));
        }
    }

    #[test]
    fn log_nav_hint_key_glyphs_stay_canonical() {
        // Drift guard: the log pane's nav-hint named/modifier keys stay canonical Title-case
        // (`Ctrl+U/D`, `PgUp/PgDn`) across both follow states — no lowercase glyph creeps in.
        for following in [false, true] {
            crate::legend::assert_canonical_key_glyphs(&log_nav_hints(following, stock()));
        }
    }

    #[test]
    fn frozen_top_stable_below_capacity() {
        // Below capacity a push does not evict, so a frozen window is untouched. 6 lines
        // + 1 head marker = 7 physical rows; following top = 3.
        let (cap, viewport) = (10, 4);
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..6 {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport);
        m.apply_intent(UiIntent::LogScrollUp); // freeze mid-buffer (top 3 → 2)
        let frozen = log_view(&m, m.started, viewport, 80).unwrap().lines;
        assert_eq!(
            frozen,
            vec![r("line 1"), r("line 2"), r("line 3"), r("line 4")]
        );
        // A push while below capacity evicts nothing → the frozen window is unchanged.
        push(&mut m, "svc", "line 6");
        let v = log_view(&m, m.started, viewport, 80).unwrap();
        assert_eq!(v.lines, frozen);
    }

    #[test]
    fn frozen_view_holds_content_across_eviction() {
        // The headline bug, in physical-row space (ADR-0042): at capacity, a frozen view
        // keeps the *same* rows under the user's eyes as the ring drops its oldest line
        // on each push — the head marker cancels the evicted line's marker, so an
        // unwrapped same-day line evicts exactly one physical row.
        let (cap, viewport) = (10, 4);
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..cap {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport);
        // 10 lines + 1 marker = 11 physical; following top = 7. Step up 3 → top 4.
        for _ in 0..3 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        let frozen = log_view(&m, m.started, viewport, 80).unwrap().lines;
        assert_eq!(
            frozen,
            vec![r("line 3"), r("line 4"), r("line 5"), r("line 6")]
        );
        // Each evicting push keeps the exact same content visible under the anchor.
        for i in cap..cap + 3 {
            push(&mut m, "svc", &format!("line {i}"));
            let v = log_view(&m, m.started, viewport, 80).unwrap();
            assert_eq!(v.lines, frozen, "content held after pushing line {i}");
        }
    }

    #[test]
    fn frozen_clamps_to_oldest_when_anchor_evicted() {
        // Once the anchored content itself ages out, the view clamps to the top (the head
        // marker + oldest surviving line) and stays frozen — never jumping to Following.
        let (cap, viewport) = (10, 4);
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..cap {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport);
        for _ in 0..3 {
            m.apply_intent(UiIntent::LogScrollUp); // freeze anchored mid-buffer
        }
        // Push until the anchored rows (and several more) have aged out of the ring.
        for i in cap..cap + 6 {
            push(&mut m, "svc", &format!("line {i}"));
        }
        assert!(
            !m.ui.log_scroll().is_following(),
            "never jumps to Following"
        );
        let v = log_view(&m, m.started, viewport, 80).unwrap();
        // Clamped to the top: the head marker, then the oldest surviving line (line 6).
        assert_eq!(v.lines[0], MARK_26);
        assert_eq!(
            v.lines[1],
            r("line 6"),
            "oldest surviving line below the marker"
        );
    }

    #[test]
    fn following_tails_across_eviction() {
        // A following view keeps tailing the bottom across eviction — `on_evict` is a
        // no-op for Following, so its top stays derived from the live physical count.
        let (cap, viewport) = (10, 4);
        let mut m = model_with_small_ring("svc", cap);
        for i in 0..cap {
            push(&mut m, "svc", &format!("line {i}"));
        }
        open_log(&mut m, viewport); // fresh log follows
        assert!(m.ui.log_scroll().is_following());
        for i in cap..cap + 5 {
            push(&mut m, "svc", &format!("line {i}"));
            let v = log_view(&m, m.started, viewport, 80).unwrap();
            // Always the last page: the four newest lines (rendered).
            let newest: Vec<String> = ((i - 3)..=i).map(|j| r(&format!("line {j}"))).collect();
            assert_eq!(v.lines, newest, "following tails after pushing line {i}");
        }
    }

    #[test]
    fn scrollbar_thumb_is_proportional_and_pins_at_the_bottom() {
        // 100 lines, viewport 10: at the bottom the thumb pins to the last rows.
        let bar = scrollbar(100, 10, 90).unwrap();
        assert_eq!(bar.track_len, 10);
        assert_eq!(
            bar.thumb_start + bar.thumb_len,
            bar.track_len,
            "pinned to bottom"
        );
        // At the top the thumb starts at row 0.
        let top = scrollbar(100, 10, 0).unwrap();
        assert_eq!(top.thumb_start, 0);
    }
}
