//! **Pure** scrollbar thumb geometry (ADR-0027): the `░` track / `█` thumb math a
//! scrolling body view (the log view and the run-tree view) shares. No TTY, no clock,
//! no rendering-toolkit types — a `(total, viewport, top)` triple in, a neutral
//! [`Scrollbar`] out, so the one implementation is unit-tested without a terminal and
//! both consumers read the *same* thumb (mirroring the shared rail/label discipline in
//! [`crate::treeview`]). The shell paints [`Scrollbar`] into a 1-column gutter.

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_thumb_tracks_the_viewport_over_the_track() {
        // (case, total, viewport, top → (track_len, thumb_start, thumb_len), or `None` when
        // everything fits).
        let cases = [
            ("a short body fits", 5, 10, 0, None),
            ("an exact fit shows no bar", 10, 10, 0, None),
            ("a zero viewport clamps to one row", 1, 0, 0, None),
            (
                "the thumb is the visible fraction",
                100,
                10,
                0,
                Some((10, 0, 1)),
            ),
            (
                "half the body fills half the track",
                20,
                10,
                0,
                Some((10, 0, 5)),
            ),
            (
                "a near-unity fraction stops one short",
                11,
                10,
                0,
                Some((10, 0, 9)),
            ),
            (
                "the end of the scroll pins to the bottom",
                100,
                10,
                90,
                Some((10, 9, 1)),
            ),
            (
                "scrolling past the end clamps",
                100,
                10,
                500,
                Some((10, 9, 1)),
            ),
            (
                "a one-row track still shows a thumb",
                1000,
                1,
                0,
                Some((1, 0, 1)),
            ),
            (
                "one row of overflow moves the thumb by one",
                11,
                10,
                1,
                Some((10, 1, 9)),
            ),
        ];
        for (case, total, viewport, top, want) in cases {
            let got = scrollbar(total, viewport, top)
                .map(|bar| (bar.track_len, bar.thumb_start, bar.thumb_len));
            assert_eq!(got, want, "{case}");
        }
    }
}
