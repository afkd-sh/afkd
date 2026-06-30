//! **Pure** log-view layout (ADR-0027): a [`DashboardModel`] in the log view (plus
//! the current instant and the viewport height, passed as data) → a neutral
//! [`LogView`] the shell turns into `ratatui` widgets.
//!
//! No TTY, no clock, and **no `ratatui` types**: the visible-line window, the
//! `start–end/total` line range, and the scrollbar thumb geometry are plain
//! arithmetic over the service's [`LogRing`](crate::logring::LogRing) and the
//! [`LogScroll`](crate::model::LogScroll) state, so the whole thing is unit-tested
//! without a terminal (mirroring [`crate::layout`] for the list view). Long lines are
//! truncated on **character** boundaries (never mid-byte), single-width-glyph safe.

use std::time::Instant;

use crate::model::DashboardModel;

/// The neutral log view: a title bar, the visible log lines, the scrollbar geometry,
/// the line-range label, and a footer of log-view keys (ADR-0027). The shell pins the
/// title/footer and renders the lines + scrollbar between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogView {
    /// The title-bar text: `afkd › N service · state · elapsed · start–end/total`.
    pub title: String,
    /// The visible log lines (the window `[top, top+viewport)`), already
    /// char-truncated to the content width. Oldest → newest.
    pub lines: Vec<String>,
    /// The scrollbar geometry for the body chunk (ADR-0027): the thumb's offset and
    /// length in rows. `None` when everything fits (no scrollbar drawn).
    pub scrollbar: Option<Scrollbar>,
    /// The footer of log-view keybindings, with a follow indicator.
    pub footer: String,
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

/// Lay the log view out into a neutral [`LogView`] (ADR-0027). `now` measures the
/// service's elapsed busy time for the title; `viewport` is the visible body height
/// (rows) the scroll math clamps against; `content_width` is the per-line character
/// budget for truncation. Returns `None` when the model is not in the log view or the
/// logged service is unknown.
pub fn log_view(
    model: &DashboardModel,
    now: Instant,
    viewport: usize,
    content_width: usize,
) -> Option<LogView> {
    let card = model.log_card()?;
    let scroll = model.ui.log_scroll();
    let total = card.log.len();
    let viewport = viewport.max(1);
    let top = scroll.top_line(total, viewport);

    // The visible window [top, top+viewport), char-truncated to the content width.
    let lines: Vec<String> = card
        .log
        .iter()
        .skip(top)
        .take(viewport)
        .map(|l| truncate_chars(l, content_width))
        .collect();

    // 1-based inclusive line range shown, e.g. `128–139/139`. An empty log shows
    // `0–0/0`.
    let (start, end) = if total == 0 {
        (0, 0)
    } else {
        (top + 1, (top + lines.len()).max(top + 1))
    };
    let range = format!("{start}–{end}/{total}");

    let elapsed = card
        .in_flight_since
        .map(|since| format_elapsed(now.saturating_duration_since(since)))
        .unwrap_or_else(|| "—".to_string());

    let title = format!(
        "afkd › {} · {} · {} · {}",
        card.name,
        card.badge.label(),
        elapsed,
        range,
    );

    let scrollbar = scrollbar(total, viewport, top);
    let footer = footer(scroll.is_following());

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
/// states (a fault is already hinted in the title-bar badge).
fn footer(following: bool) -> String {
    let follow = if following {
        "f follow ●"
    } else {
        "f follow ○"
    };
    format!(
        "[l]/[esc] back   k/j or ↑↓ scroll   ctrl-u/d ½page · pgup/pgdn page   g/G top/bot   {follow}   ? help   q quit"
    )
}

/// Truncate `s` to at most `width` **characters** (not bytes), so a multi-byte glyph
/// is never sliced mid-codepoint (ADR-0027 char-safe truncation). When truncation
/// happens the last visible character is replaced with `…` so the cut is visible;
/// `width == 0` yields an empty string.
fn truncate_chars(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut chars = s.chars();
    // Fast path: fits whole (count up to width+1 to detect overflow without scanning
    // the entire string for long lines).
    let head: String = chars.by_ref().take(width).collect();
    if chars.next().is_none() {
        // The whole string fit within `width` chars.
        head
    } else {
        // Overflowed: keep width-1 chars and append the ellipsis (single-width glyph).
        let kept: String = head.chars().take(width.saturating_sub(1)).collect();
        format!("{kept}…")
    }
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
    use crate::logsink::LogLine;
    use crate::model::{CardModel, UiIntent, ViewMode};
    use afkd_engine::log::LogStream;

    fn model_with_log(name: &str, lines: usize) -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(name, "manual", false)],
        );
        for i in 0..lines {
            m.apply_log(LogLine {
                service: name.into(),
                stream: LogStream::Stdout,
                line: format!("[{name}] line {i}"),
            });
        }
        m
    }

    /// Open the log for the selected service and stamp a viewport.
    fn open_log(m: &mut DashboardModel, viewport: usize) {
        m.set_log_viewport(viewport);
        m.apply_intent(UiIntent::LogToggle);
        assert!(matches!(m.ui.view(), ViewMode::Log { .. }));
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
                                               // All 5 fit in a viewport of 10 → range 1–5/5.
        assert!(v.title.contains("1–5/5"), "got {:?}", v.title);
    }

    #[test]
    fn following_shows_the_last_page() {
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10); // fresh log starts following
        let v = log_view(&m, m.started, 10, 80).unwrap();
        // The window is the last 10 lines: 91–100/100.
        assert!(v.title.contains("91–100/100"), "got {:?}", v.title);
        assert_eq!(v.lines.len(), 10);
        assert_eq!(v.lines.first().unwrap(), "[svc] line 90");
        assert_eq!(v.lines.last().unwrap(), "[svc] line 99");
    }

    #[test]
    fn scrolling_up_moves_the_window_and_shows_a_scrollbar() {
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10);
        // Scroll up 5 lines off the bottom.
        for _ in 0..5 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        let v = log_view(&m, m.started, 10, 80).unwrap();
        // top was 90 (following), now 85 → range 86–95/100.
        assert!(v.title.contains("86–95/100"), "got {:?}", v.title);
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
        let v = log_view(&m, m.started, 20, 80).unwrap();
        assert!(v.scrollbar.is_none());
    }

    #[test]
    fn top_jump_pins_to_the_first_line() {
        let mut m = model_with_log("svc", 100);
        open_log(&mut m, 10);
        m.apply_intent(UiIntent::LogTop);
        let v = log_view(&m, m.started, 10, 80).unwrap();
        assert!(v.title.contains("1–10/100"), "got {:?}", v.title);
        let bar = v.scrollbar.unwrap();
        assert_eq!(bar.thumb_start, 0, "thumb at the very top");
    }

    #[test]
    fn footer_shows_the_keys_and_the_follow_indicator() {
        let mut m = model_with_log("svc", 3);
        open_log(&mut m, 10);
        let v = log_view(&m, m.started, 10, 70).unwrap();
        assert!(v.footer.contains("back"));
        assert!(v.footer.contains("scroll"));
        assert!(v.footer.contains("top/bot"));
        assert!(v.footer.contains("q quit"));
        // The scroll legend leads with `k/j` now (not the old `i/j` — the headline bug
        // fix half), and the footer advertises `? help`.
        assert!(v.footer.contains("k/j"), "got {:?}", v.footer);
        assert!(v.footer.contains("help"), "got {:?}", v.footer);
        assert!(!v.footer.contains("i/j"), "got {:?}", v.footer);
        // ADR-0032: the paging keys read lowercase, matching the help legend's spelling,
        // and the old capitalized caret form (`^U/^D`) is gone.
        assert!(v.footer.contains("ctrl-u/d"), "got {:?}", v.footer);
        assert!(v.footer.contains("pgup/pgdn"), "got {:?}", v.footer);
        assert!(!v.footer.contains("^U"), "got {:?}", v.footer);
        // Fresh log follows → lit indicator.
        assert!(v.footer.contains("f follow ●"), "got {:?}", v.footer);
        // Disengage follow → unlit.
        m.apply_intent(UiIntent::LogFollowToggle);
        let v = log_view(&m, m.started, 10, 70).unwrap();
        assert!(v.footer.contains("f follow ○"), "got {:?}", v.footer);
    }

    #[test]
    fn long_lines_are_truncated_on_char_boundaries_with_an_ellipsis() {
        // A line of multi-byte glyphs longer than the width must cut cleanly.
        let s = "ααααααα"; // 7 two-byte chars
        let out = truncate_chars(s, 4);
        assert_eq!(out.chars().count(), 4, "exactly width chars");
        assert!(out.ends_with('…'));
        // No panic / valid UTF-8 (Rust strings are always valid; the point is the cut
        // landed on a char boundary — proven by the char count above).
        assert_eq!(truncate_chars("abc", 10), "abc"); // fits whole, untouched
        assert_eq!(truncate_chars("abc", 0), "");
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
