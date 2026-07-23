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
    fn everything_fitting_yields_no_thumb() {
        // total ≤ viewport ⇒ no scrollbar (the body fits, nothing to scroll), including the
        // exact-fit boundary and the degenerate zero-viewport clamp (viewport floors at 1, so
        // a lone line in a zero-height pane still "fits").
        assert_eq!(scrollbar(5, 10, 0), None);
        assert_eq!(scrollbar(10, 10, 0), None, "exact fit shows no bar");
        assert_eq!(
            scrollbar(1, 0, 0),
            None,
            "a zero viewport clamps to one row"
        );
    }

    #[test]
    fn the_thumb_is_proportional_and_never_spans_the_whole_track() {
        // A long body in a short viewport: the thumb length is the visible fraction
        // (⌊viewport·track/total⌋, ≥ 1) but is capped one row short of the track so the user
        // always sees there is more beyond it.
        let bar = scrollbar(100, 10, 0).expect("100 ≫ 10 overflows");
        assert_eq!(bar.track_len, 10);
        assert_eq!(bar.thumb_len, 1, "10·10/100 = 1 row");
        assert!(bar.thumb_len < bar.track_len, "never the whole track");
        assert_eq!(
            bar.thumb_start, 0,
            "scrolled to the top, the thumb starts at row 0"
        );
        // Half-overflow fills half the track; the cap (track − 1 = 9) does not bite at 5.
        assert_eq!(scrollbar(20, 10, 0).unwrap().thumb_len, 5);
        // The largest fraction (total one past viewport) still stops one row short of the
        // whole track — ⌊10·10/11⌋ = 9, so the thumb is 9 of 10 rows, never all 10.
        let nearly = scrollbar(11, 10, 0).expect("11 > 10 overflows");
        assert_eq!(nearly.thumb_len, 9);
        assert!(
            nearly.thumb_len < nearly.track_len,
            "held one short of the full track even at a near-unity fraction: {nearly:?}"
        );
    }

    #[test]
    fn the_thumb_pins_to_the_track_bottom_at_the_end_of_the_scroll() {
        // At the last scroll position (top == total − viewport) the thumb's end meets the
        // track's end, so the very bottom of the body reads as "at the bottom".
        let bar = scrollbar(100, 10, 90).expect("overflows");
        assert_eq!(
            bar.thumb_start + bar.thumb_len,
            bar.track_len,
            "pinned to bottom"
        );
        // Scrolling past the end cannot over-run the track — the start clamps to the last
        // valid row rather than indexing off the track.
        let over = scrollbar(100, 10, 500).unwrap();
        assert_eq!(over.thumb_start, over.track_len - over.thumb_len);
    }

    #[test]
    fn a_one_row_track_still_shows_a_thumb() {
        // A 1-row viewport: `track_len - 1` would collapse the thumb cap to 0, so the cap
        // floors at 1 and a thumb (the whole 1-row track) still renders — a shown scrollbar
        // is never invisible.
        let bar = scrollbar(1000, 1, 0).expect("1000 ≫ 1 overflows");
        assert_eq!(bar.track_len, 1);
        assert_eq!(bar.thumb_len, 1, "the cap floors at one row, never zero");
        assert_eq!(bar.thumb_start, 0);
    }

    #[test]
    fn one_row_of_overflow_moves_the_thumb_by_exactly_one() {
        // The smallest overflow (total == viewport + 1): a 1-row window slides the thumb by
        // exactly one row from top to bottom, so both extremes stay reachable and distinct.
        let top = scrollbar(11, 10, 0).expect("11 > 10 overflows");
        let bottom = scrollbar(11, 10, 1).unwrap();
        assert_eq!(top.thumb_start, 0, "top of the scroll");
        assert_eq!(
            bottom.thumb_start + bottom.thumb_len,
            bottom.track_len,
            "one line down pins to the bottom"
        );
        assert_ne!(
            top.thumb_start, bottom.thumb_start,
            "the two scroll positions render distinct thumbs"
        );
    }
}
