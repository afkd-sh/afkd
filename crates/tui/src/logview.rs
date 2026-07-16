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

use crate::legend::Hint;
use crate::logring::{LogEntry, LogRing};
use crate::model::DashboardModel;

/// The neutral log view: a title bar, the visible physical rows, the scrollbar
/// geometry, the row-range label, and a footer of log-view keys (ADR-0027/0042). The
/// shell pins the title/footer and renders the rows + scrollbar between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogView {
    /// The title-bar text: `afkd › N service · state · elapsed · start–end/total`.
    pub title: String,
    /// The visible physical rows (the window `[top, top+viewport)` over the expanded
    /// ring: day markers + display-width-wrapped lines). Oldest → newest, one `String`
    /// per rendered terminal row.
    pub lines: Vec<String>,
    /// The scrollbar geometry for the body chunk (ADR-0027): the thumb's offset and
    /// length in rows. `None` when everything fits (no scrollbar drawn).
    pub scrollbar: Option<Scrollbar>,
    /// The footer of log-view keybindings, with a follow indicator.
    pub footer: Vec<Hint>,
}

/// The scrollbar thumb geometry over the body's `track_len` rows: the thumb starts at
/// `thumb_start` and spans `thumb_len` rows (both clamped into `0..track_len`). The
/// shell paints `░` for the track and `█` for the thumb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollbar {
    /// The track height in rows (the visible body height).
    pub track_len: usize,
    /// The thumb's first row, `0`-based from the track top.
    pub thumb_start: usize,
    /// The thumb's length in rows (at least 1 when a scrollbar shows).
    pub thumb_len: usize,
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
pub fn log_view(
    model: &DashboardModel,
    now: Instant,
    viewport: usize,
    content_width: usize,
) -> Option<LogView> {
    let card = model.log_card()?;
    let scroll = model.ui.log_scroll();

    // Expand the whole ring into physical rows (markers + wrapped lines); all the
    // scroll math below is over this width-coupled physical sequence.
    let rows = expand(&card.log, content_width);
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
    let footer = footer(scroll.is_following(), model.ui.log_from_tree());

    Some(LogView {
        title,
        lines,
        scrollbar,
        footer,
    })
}

/// The scrollbar thumb geometry for `total` lines in a `viewport` of rows scrolled to
/// `top` (ADR-0027). `None` when everything fits (`total <= viewport`). The thumb
/// length is proportional to the visible fraction (at least 1 row), and its start is
/// proportional to the scroll position, pinned to the track bottom at the end.
pub fn scrollbar(total: usize, viewport: usize, top: usize) -> Option<Scrollbar> {
    let viewport = viewport.max(1);
    if total <= viewport {
        return None;
    }
    let track_len = viewport;
    // Thumb length ∝ visible fraction, at least 1, and (where the track is taller than
    // one row) never the whole track so the user can always see there is more. On a
    // 1-row track `track_len - 1` would collapse the thumb to 0 — so clamp the cap to at
    // least 1, guaranteeing a thumb always renders when a scrollbar is shown.
    let thumb_cap = (track_len - 1).max(1);
    let thumb_len = ((viewport * track_len) / total).max(1).min(thumb_cap);
    let max_top = total - viewport;
    let max_thumb_start = track_len - thumb_len;
    // Thumb start ∝ scroll position; at the bottom (top == max_top) it pins to the
    // last valid row so the end of the log reads as "at the bottom". `checked_div`
    // yields `None` when `max_top == 0` (everything but one line fits) → start at row 0.
    let thumb_start = (top * max_thumb_start).checked_div(max_top).unwrap_or(0);
    Some(Scrollbar {
        track_len,
        thumb_start: thumb_start.min(max_thumb_start),
        thumb_len,
    })
}

/// The log-view footer (ADR-0027): the keybindings with a follow indicator (`●` lit
/// when following). The footer is purely the key legend so it stays stable across
/// states (a fault is already hinted in the title-bar badge). `back_to_tree` names the
/// `o`/`Esc` route: `tree` when the log was drilled into from the run tree (ADR-0068
/// amendment, the default path), else the plain `back` to the list.
pub(crate) fn footer(following: bool, back_to_tree: bool) -> Vec<Hint> {
    // Only `f` is the key, so only it whitens; the live `●`/`○` follow glyph stays in the
    // label, free to change with state.
    let follow = if following {
        "follow ●"
    } else {
        "follow ○"
    };
    let back = if back_to_tree { "tree" } else { "back" };
    vec![
        Hint::key("o/Esc", back),
        Hint::key("k/j or ↑↓", "scroll"),
        Hint::key("Ctrl+U/D", "½page"),
        Hint::key("PgUp/PgDn", "page"),
        Hint::key("g/G", "top/bot"),
        Hint::key("f", follow),
        Hint::key("?", "help"),
        Hint::key("q", "quit"),
    ]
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

/// The number of physical rows the whole `ring` occupies at `width` — the leading
/// marker, one marker per civil-day rollover, plus each entry's wrapped row span
/// (ADR-0042). The same count [`expand`] produces, computed **without** building the
/// row strings, so the model's scroll math ([`apply_intent`](DashboardModel::apply_intent))
/// clamps against the physical total that `log_view` renders. `0` for an empty ring.
pub(crate) fn physical_rows(ring: &LogRing, width: usize) -> usize {
    let mut rows = 0;
    let mut prev_date: Option<(i32, u8, u8)> = None;
    for entry in ring.iter() {
        let date = civil_date(&entry.stamp);
        if Some(date) != prev_date {
            rows += 1;
            prev_date = Some(date);
        }
        rows += wrap_rows_of(entry, width);
    }
    rows
}

/// The physical-row offset of the first line the ring holds for trace `node` (ADR-0068):
/// the same leading-marker + per-rollover-marker + wrapped-span accumulation
/// [`physical_rows`]/[`expand`] do, stopping at the first entry tagged with `node`. The row
/// the log view's jump-to-node (`o`/`enter`) freezes at, so the reader lands on the leaf's
/// own output rather than the tail. `None` when the ring holds no line for that node (evicted,
/// or none captured) — the caller anchors at the top.
pub(crate) fn first_row_of_node(ring: &LogRing, width: usize, node: u64) -> Option<usize> {
    let mut rows = 0;
    let mut prev_date: Option<(i32, u8, u8)> = None;
    for entry in ring.iter() {
        let date = civil_date(&entry.stamp);
        if Some(date) != prev_date {
            rows += 1;
            prev_date = Some(date);
        }
        if entry.node == Some(node) {
            return Some(rows);
        }
        rows += wrap_rows_of(entry, width);
    }
    None
}

/// Expand the whole `ring` into its physical-row sequence (ADR-0042): iterate entries
/// oldest → newest, and before an entry whose civil date differs from the previous one
/// push a `-- YYYY-MM-DD --` marker — which yields a **leading** marker before the first
/// entry and one at every day rollover — then push the entry's display-width-wrapped
/// rows. Markers are single physical rows (never wrapped). The result is the exact row
/// sequence the scroll math (window, range, scrollbar) counts over.
fn expand(ring: &LogRing, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut prev_date: Option<(i32, u8, u8)> = None;
    for entry in ring.iter() {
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
        m.apply_intent(UiIntent::LogToggle);
        assert!(matches!(m.ui.view(), ViewMode::Log { .. }));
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
        let rows = expand(&ring, 80);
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
        let rows = expand(&same, 80);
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
        let rows = expand(&ring, 80);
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
        let rows = expand(&ring, 20);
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

    /// `first_row_of_node` returns the physical-row offset of a node's first line — the
    /// leading marker + preceding lines, stopping at the first entry tagged with the node;
    /// `None` when the ring holds no line for it (evicted / none captured).
    #[test]
    fn first_row_of_node_anchors_at_the_nodes_first_line() {
        let mut ring = LogRing::new(10);
        ring.push(LogEntry {
            stamp: stamp(),
            text: "container line".into(),
            node: Some(1),
        });
        ring.push(LogEntry {
            stamp: stamp(),
            text: "the failing line".into(),
            node: Some(2),
        });
        // Head marker (row 0) + node-1 line (row 1) → node 2 begins at row 2.
        assert_eq!(first_row_of_node(&ring, 80, 2), Some(2));
        assert_eq!(first_row_of_node(&ring, 80, 1), Some(1));
        assert_eq!(first_row_of_node(&ring, 80, 9), None, "absent node → None");
    }

    #[test]
    fn no_log_view_yields_none() {
        let m = model_with_log("svc", 3);
        // Still in the list view → no log layout.
        assert!(log_view(&m, m.started, 10, 70).is_none());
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
    fn footer_shows_the_keys_and_the_follow_indicator() {
        let mut m = model_with_log("svc", 3);
        open_log(&mut m, 10);
        let v = log_view(&m, m.started, 10, 70).unwrap();
        let ft = crate::legend::render_text(&v.footer);
        // The keys whiten structurally now — no brackets anywhere, `back` joins tightly.
        assert!(ft.contains("o/Esc back"), "got {ft:?}");
        assert!(!ft.contains('['), "no brackets survive: {ft:?}");
        assert!(
            v.footer.contains(&Hint::key("o/Esc", "back")),
            "got {:?}",
            v.footer
        );
        assert!(ft.contains("scroll"));
        assert!(ft.contains("g/G top/bot"), "got {ft:?}");
        assert!(
            v.footer.contains(&Hint::key("q", "quit")),
            "got {:?}",
            v.footer
        );
        // The scroll legend leads with `k/j` now (not the old `i/j` — the headline bug
        // fix half), and the footer advertises `? help`.
        assert!(ft.contains("k/j"), "got {ft:?}");
        assert!(ft.contains("? help"), "got {ft:?}");
        assert!(!ft.contains("i/j"), "got {ft:?}");
        // The paging keys use the canonical Title-case glyphs, matching the help legend's
        // spelling, and the old capitalized caret form (`^U/^D`) is gone.
        assert!(ft.contains("Ctrl+U/D"), "got {ft:?}");
        assert!(ft.contains("PgUp/PgDn"), "got {ft:?}");
        assert!(!ft.contains("^U"), "got {ft:?}");
        // Hints are separated by exactly two spaces — the `·` sub-group separator is
        // folded away and no 3-space run survives.
        assert!(!ft.contains(" · "), "got {ft:?}");
        assert!(!ft.contains("½page ·"), "got {ft:?}");
        assert!(!ft.contains("   "), "got {ft:?}");
        // Only `f` is the key — it whitens, while the live `●`/`○` follow glyph
        // stays in the label. Fresh log follows → lit.
        assert!(ft.contains("f follow ●"), "got {ft:?}");
        // Disengage follow → unlit.
        m.apply_intent(UiIntent::LogFollowToggle);
        let v = log_view(&m, m.started, 10, 70).unwrap();
        assert!(
            crate::legend::render_text(&v.footer).contains("f follow ○"),
            "got {:?}",
            v.footer
        );
    }

    #[test]
    fn footer_names_the_back_route_by_provenance() {
        // The back hint advertises where `o`/`Esc` returns to — the run **tree** when the
        // log was drilled into from it, else the plain `back` to the list.
        assert!(
            footer(false, true).contains(&Hint::key("o/Esc", "tree")),
            "drilled from the tree names the tree route",
        );
        assert!(
            !footer(false, true).contains(&Hint::key("o/Esc", "back")),
            "the tree route replaces the plain back hint",
        );
        assert!(
            footer(false, false).contains(&Hint::key("o/Esc", "back")),
            "a whole-service log keeps the plain back-to-list hint",
        );
    }

    #[test]
    fn footer_key_glyphs_stay_canonical() {
        // Drift guard: the log footer's named/modifier keys stay canonical Title-case
        // (`o/Esc`, `Ctrl+U/D`, `PgUp/PgDn`) — no lowercase glyph creeps back into a
        // `Hint::Key`. Cover both the follow states and both back-route provenances.
        for following in [false, true] {
            for from_tree in [false, true] {
                crate::legend::assert_canonical_key_glyphs(&footer(following, from_tree));
            }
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
