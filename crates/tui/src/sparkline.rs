//! Map a series of activity magnitudes (ms) to a one-line sparkline (ADR-0024,
//! ADR-0036).
//!
//! **Pure**: a total function from `&[u32]` to a `String`, no TTY, no clock, no
//! allocation beyond the result. Three glyph styles form a degradation ladder
//! (ADR-0036): a high-resolution **Braille** style (two sub-columns × four dot-rows
//! per cell, packing two samples per cell), a **Block** ramp (the hardcoded default —
//! seven lower-eighth Block Elements), and a 4-glyph ASCII fallback. No high-res glyph
//! leaks into the block/ASCII output and vice-versa, and every style renders one BMP,
//! EAW-narrow cell per glyph.
//!
//! **Absolute scaling** (ADR-0036): each sample is scaled against a fixed busy ceiling
//! ([`BUSY_CEILING_MS`]) rather than relative to the window's own min/max — a sample of
//! `0` ms reads lowest, one at or above the ceiling reads highest. A sustained-busy
//! window therefore reads sustained-high (not a flat baseline), and an idle→busy window
//! shows a rising edge. (This intentionally replaces the original relative
//! "all-equal ⇒ flat baseline" rule, which collapsed a uniformly-busy window to the
//! lowest glyph — see ADR-0036.)
//!
//! **Width policy** (ADR-0036): the caller passes the target glyph `width`; the renderer
//! shows the **newest** samples that fit — `width` cells, consuming `width ×
//! samples_per_cell` samples (2 for Braille, 1 for Block/Ascii), oldest-left. `width ==
//! 0` or empty input ⇒ the empty string.
//!
//! **Liveness gate** (ADR-0036): the caller also passes whether the service is `alive`
//! (its badge is live/transitional). On the Braille path an **alive** service renders a
//! continuous baseline low line (`U+28C0`) under every cell — an idle cell is the bare
//! baseline, any non-zero busy sample sits ≥ 1 notch above it, and an under-filled lane is
//! left-padded with baseline cells to the full `width` (so a short ring still fills the
//! column, older-left, real data newest-right). A **stopped/dead** service renders a blank
//! idle cell (`U+2800`) but lights any non-zero busy sample at ≥ 1 dot (no longer dropping
//! sub-threshold fires), and is not padded, so a short stopped lane stays short. The ramp
//! styles ignore `alive` (dormant fallbacks, no baseline) but still honour the magnitude
//! floor: any `ms > 0` sample renders ≥ the ramp's lowest non-zero glyph (`▂` / `-`), so
//! only a genuinely idle `0 ms` sample renders the bottom/blank idle glyph. The floor is a
//! style-independent magnitude rule keyed on `ms > 0` — see [`busy_level`].

/// The glyph style a [`sparkline`] renders with — the degradation ladder (ADR-0036).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparkStyle {
    /// High-resolution Braille (`U+2800`–`U+28FF`): two sub-columns × four dot-rows per
    /// cell, packing **two** samples per cell (the effective resolution above the block
    /// ramp). The higher-resolution opt-in above the default [`Block`](SparkStyle::Block)
    /// ramp. Single code point, BMP, no variation selector, EAW-narrow on non-CJK
    /// terminals — width-stable.
    Braille,
    /// The lower-eighth Block Elements ramp `▁▂▃▄▅▆▇` (`U+2581`–`U+2587`, seven
    /// levels). Named by its glyph family — both this and Braille are Unicode, so
    /// "Block" is what distinguishes it.
    Block,
    /// The ASCII fallback `.-+#` (four levels) for terminals with poor Unicode
    /// coverage.
    Ascii,
}

/// The unconditional default sparkline style (ADR-0036): the [`Block`](SparkStyle::Block)
/// ramp. Block Elements render correctly on essentially any font, so this is the
/// safe-on-any-terminal default; the higher-resolution [`Braille`](SparkStyle::Braille)
/// style is an opt-in for terminals with good Braille coverage
/// (`sparkline_style braille`). The single source of truth both `layout.rs` and
/// `shell.rs` reference, so the default lives in exactly one place. No
/// terminal-capability detection gates it — the default is hardcoded.
pub const DEFAULT_SPARK_STYLE: SparkStyle = SparkStyle::Block;

impl SparkStyle {
    /// Map a configured `sparkline_style` token to its style, or `None` for any
    /// unrecognized word. The **sole** place the three token strings live, so the
    /// enum stays the single source of truth for the value↔style mapping. Bare
    /// lowercase words, case-sensitive — matching the `parse_bool`/`parse_duration`
    /// convention (so `Block`/`BLOCK` are invalid, not fuzzy-matched).
    pub fn from_token(s: &str) -> Option<SparkStyle> {
        match s {
            "block" => Some(SparkStyle::Block),
            "braille" => Some(SparkStyle::Braille),
            "ascii" => Some(SparkStyle::Ascii),
            _ => None,
        }
    }
}

/// The per-sample magnitude (ms) that reads as **fully busy** — the top of the absolute
/// scale (ADR-0036). Fixed to one `SAMPLE_CADENCE` worth of busy time (1000 ms): a
/// sample covering a whole sample interval of in-flight work saturates the top glyph,
/// idle (`0`) reads lowest, and a magnitude at or above this clamps to the top. It lives
/// here (the pure layer must not import the shell), so the `cadence_matches_busy_ceiling`
/// drift-guard test (shell.rs) fails loudly if it ever diverges from `SAMPLE_CADENCE`.
pub(crate) const BUSY_CEILING_MS: u32 = 1000;

/// The Block Elements ramp, low → high.
const BLOCK_RAMP: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇'];
/// The ASCII fallback ramp, low → high — monotonic in both height and ink so a
/// rising series reads as a ramp (`.` < `-` < `+` < `#`).
const ASCII_RAMP: &[char] = &['.', '-', '+', '#'];

/// The left Braille sub-column dot bits, bottom → top (dots 7, 3, 2, 1). Lighting the
/// bottom `h` of these draws a left bar of height `h`.
const BRAILLE_LEFT: [u8; 4] = [0x40, 0x04, 0x02, 0x01];
/// The right Braille sub-column dot bits, bottom → top (dots 8, 6, 5, 4).
const BRAILLE_RIGHT: [u8; 4] = [0x80, 0x20, 0x10, 0x08];

/// How many samples each cell of `style` encodes: Braille packs **two** (two
/// sub-columns), the ramps one.
fn samples_per_cell(style: SparkStyle) -> usize {
    match style {
        SparkStyle::Braille => 2,
        SparkStyle::Block | SparkStyle::Ascii => 1,
    }
}

/// Render `counts` (per-interval busy magnitudes, ms) as a sparkline `width` cells wide
/// in `style` (ADR-0036). `alive` gates the Braille baseline/padding (see the module doc).
///
/// Behavior, documented and unit-tested:
/// - **Empty** input or **`width == 0`** ⇒ the empty string.
/// - **Width policy:** the newest `width × samples_per_cell` samples are shown,
///   oldest-left; a shorter window yields fewer cells (stopped) or is baseline-padded to
///   `width` (alive Braille).
/// - **Absolute scaling:** each sample maps to a level by [`level`] against
///   [`BUSY_CEILING_MS`] — `0` ms is lowest, `≥ ceiling` is highest (saturated), so a
///   fully-busy window reads high and an idle window reads low.
/// - **Liveness gate (Braille):** an `alive` lane has a baseline low line under every cell
///   and is padded to `width`; a stopped lane renders a blank idle cell and is not padded.
/// - **Total:** any slice, any `width` (incl. `0`/`1`), any `u32`, any style, either
///   liveness — no panic, no out-of-range index, never wider than `width`.
pub fn sparkline(counts: &[u32], style: SparkStyle, width: usize, alive: bool) -> String {
    if width == 0 || counts.is_empty() {
        return String::new();
    }
    // Show the newest `width × spc` samples (oldest-left); fewer when the window is
    // shorter than the column can hold.
    let spc = samples_per_cell(style);
    let shown = counts.len().min(width * spc);
    let tail = &counts[counts.len() - shown..];
    match style {
        SparkStyle::Braille => braille_cells(tail, alive, width),
        SparkStyle::Block => ramp_cells(tail, BLOCK_RAMP),
        SparkStyle::Ascii => ramp_cells(tail, ASCII_RAMP),
    }
}

/// Map a sample magnitude (ms) to a level in `[0, levels-1]` by **absolute** scaling
/// against [`BUSY_CEILING_MS`] (ADR-0036): `0` ⇒ `0`, `≥ ceiling` ⇒ `levels-1`
/// (saturated), linear and rounded between. Total for any `u32` (the `.min` keeps a huge
/// magnitude in range; the final `.min(top)` guards the rounding).
fn level(ms: u32, levels: usize) -> usize {
    let top = levels - 1;
    let clamped = ms.min(BUSY_CEILING_MS) as u64;
    let pos = (clamped * top as u64 + BUSY_CEILING_MS as u64 / 2) / BUSY_CEILING_MS as u64;
    (pos as usize).min(top)
}

/// The magnitude floor (ADR-0036), keyed on `ms > 0`: any non-zero busy sample renders at
/// **least** level `1` (the lowest non-zero glyph of its ramp), so a sub-threshold fire that
/// [`level`] would round to `0` never reads as idle; only a genuinely idle `0 ms` sample maps
/// to level `0`. Style-independent — the single place the floor lives, so every style (the
/// ramps and the Braille stopped path) shares it and a future style cannot reintroduce the
/// gap.
fn busy_level(ms: u32, levels: usize) -> usize {
    if ms > 0 {
        level(ms, levels).max(1)
    } else {
        0
    }
}

/// Render `samples` onto a one-per-cell glyph `ramp` by absolute scaling (the Block and
/// ASCII styles). Floored via [`busy_level`]: any `ms > 0` sample renders ≥ the ramp's
/// second glyph, so the bottom glyph is idle-only.
fn ramp_cells(samples: &[u32], ramp: &[char]) -> String {
    samples
        .iter()
        .map(|&ms| ramp[busy_level(ms, ramp.len())])
        .collect()
}

/// The dot bits for a bar of `height` (0..=4) in a Braille sub-column: the bottom
/// `height` dots of `dots` (ordered bottom → top). Height `0` lights nothing.
fn braille_bits(height: usize, dots: &[u8; 4]) -> u8 {
    dots[..height.min(4)].iter().fold(0, |acc, &b| acc | b)
}

/// The Braille sub-column bar height (0..=4) for a `sample`, gated on `alive` (ADR-0036).
/// `None` is an absent partner (a lone trailing half-cell) or a pad cell. On the **alive**
/// path the bottom dot is reserved as a baseline floor, so every cell has a continuous low
/// line (height ≥ 1) and a non-zero busy sample sits ≥ 1 notch above it; on the **stopped**
/// path a missing/idle sample is blank, but any non-zero busy sample floors to ≥ 1 dot (the
/// five-level magnitude scale above the floor is preserved).
fn braille_height(sample: Option<u32>, alive: bool) -> usize {
    match (alive, sample) {
        // Stopped: a pad/absent partner is blank; a sample is floored via `busy_level` so an
        // idle (`0 ms`) sample is blank and any busy (`> 0 ms`) sample is `level(ms, 5)`
        // floored to ≥ 1 (a sub-125 ms fire never vanishes; the floor lifts only the bottom
        // non-zero band, higher magnitudes keep their scale) — the same magnitude floor the
        // ramps use, shared through [`busy_level`].
        (false, None) => 0,
        (false, Some(ms)) => busy_level(ms, 5),
        // Alive: a pad/absent partner and an idle sample render the baseline floor; a
        // non-zero busy sample is ≥ baseline+1, clamped to a full bar (busy resolution
        // narrows to three heights above the baseline — see ADR-0036).
        (true, None) => 1,
        (true, Some(0)) => 1,
        (true, Some(ms)) => (level(ms, 4) + 2).min(4),
    }
}

/// Render `samples` as Braille cells (ADR-0036): each cell packs two adjacent samples as
/// two vertical bars (oldest sample in the left sub-column) via [`braille_height`], gated
/// on `alive`. An **alive** lane shorter than `width` is left-padded with baseline cells
/// (`U+28C0`) out to `width` — older-left, so real samples stay newest-right and the
/// bottom line is continuous across the whole column. A **stopped** lane is never padded
/// (it may render short or blank). `cells.len() ≤ width` always (`shown ≤ width × 2`), so
/// the output never exceeds `width`. Every emitted code point is in `U+2800..=U+28FF`.
fn braille_cells(samples: &[u32], alive: bool, width: usize) -> String {
    let cell = |left: usize, right: usize| {
        let bits = braille_bits(left, &BRAILLE_LEFT) | braille_bits(right, &BRAILLE_RIGHT);
        // `0x2800 | bits` (bits ≤ 0xFF) is always a valid Braille scalar; the `unwrap_or`
        // keeps the function total without a reachable fallback.
        char::from_u32(0x2800 | bits as u32).unwrap_or('\u{2800}')
    };
    let cells: Vec<char> = samples
        .chunks(2)
        .map(|chunk| {
            let left = braille_height(Some(chunk[0]), alive);
            let right = braille_height(chunk.get(1).copied(), alive);
            cell(left, right)
        })
        .collect();
    // An alive lane fills the whole column: left-pad with baseline cells (older-left) so
    // the real samples stay newest-right. A stopped lane is left as-is (may be short).
    if alive && cells.len() < width {
        let baseline = cell(1, 1);
        let mut out = String::with_capacity(width);
        out.extend(std::iter::repeat_n(baseline, width - cells.len()));
        out.extend(cells);
        out
    } else {
        cells.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fully-busy ceiling, aliased for terse test inputs.
    const CEILING: u32 = BUSY_CEILING_MS;

    /// The dots of a Braille char (`0` for any non-Braille char), for asserting which
    /// sub-column a cell lit.
    fn braille_dots(c: char) -> u8 {
        let cp = c as u32;
        if (0x2800..=0x28FF).contains(&cp) {
            (cp - 0x2800) as u8
        } else {
            0
        }
    }

    // ---- Preserved invariants ------------------------------------------------

    #[test]
    fn empty_is_empty_string() {
        for style in [SparkStyle::Braille, SparkStyle::Block, SparkStyle::Ascii] {
            // Empty input is "" on both liveness paths — an alive lane with a truly empty
            // ring (the pre-first-sample frame) is still blank, not baseline-padded.
            assert_eq!(sparkline(&[], style, 8, false), "");
            assert_eq!(sparkline(&[], style, 8, true), "");
        }
    }

    #[test]
    fn width_zero_is_empty() {
        for style in [SparkStyle::Braille, SparkStyle::Block, SparkStyle::Ascii] {
            assert_eq!(sparkline(&[10, 20, 30], style, 0, false), "");
        }
    }

    #[test]
    fn is_total_for_any_input() {
        // Sweep widths (incl. 0/1), empty/odd slices, an over-ceiling magnitude, and BOTH
        // liveness paths across every style: a total function never panics, indexes out of
        // range, or (with alive padding) exceeds the target width.
        let inputs: &[Vec<u32>] = &[
            vec![],
            vec![0],
            vec![u32::MAX],
            vec![0, CEILING, u32::MAX],
            vec![1, 2, 3, 4, 5, 6, 7],
        ];
        for style in [SparkStyle::Braille, SparkStyle::Block, SparkStyle::Ascii] {
            for counts in inputs {
                for width in 0..=10 {
                    for alive in [false, true] {
                        let s = sparkline(counts, style, width, alive);
                        assert!(s.chars().count() <= width, "never exceeds the target width");
                    }
                }
            }
        }
    }

    // ---- Width policy --------------------------------------------------------

    #[test]
    fn width_caps_cell_count() {
        // Braille consumes two samples per cell; a window of ≥ 2·W samples fills exactly W.
        let samples: Vec<u32> = (0..64).map(|_| CEILING).collect();
        assert_eq!(
            sparkline(&samples, SparkStyle::Braille, 8, false)
                .chars()
                .count(),
            8
        );
        // The ramps are one sample per cell: ≥ W samples fill exactly W.
        assert_eq!(
            sparkline(&samples, SparkStyle::Block, 8, false)
                .chars()
                .count(),
            8
        );
        assert_eq!(
            sparkline(&samples, SparkStyle::Ascii, 8, false)
                .chars()
                .count(),
            8
        );
    }

    #[test]
    fn fewer_samples_fewer_cells() {
        // A STOPPED lane is not padded: Braille with n < 2·W samples ⇒ ceil(n/2) cells.
        assert_eq!(
            sparkline(&[CEILING; 5], SparkStyle::Braille, 8, false)
                .chars()
                .count(),
            3
        );
        assert_eq!(
            sparkline(&[CEILING; 4], SparkStyle::Braille, 8, false)
                .chars()
                .count(),
            2
        );
        // A ramp with n < W samples ⇒ n cells (ramps ignore the liveness gate).
        assert_eq!(
            sparkline(&[CEILING; 3], SparkStyle::Block, 8, false)
                .chars()
                .count(),
            3
        );
    }

    #[test]
    fn full_wide_ring_fills_to_the_right_edge() {
        // The `min(len, width × spc)` cap consumes the full `width × spc` window when the
        // slice is long enough: a wide column fed a slice of `2 × width` ceiling samples
        // renders exactly `width` cells, every one full busy data (`U+28FF`) — NO baseline-pad
        // (`U+28C0`) cells. (A shorter slice of only `2 × 128` samples would left-pad to
        // `width`, leaving `width − 128` pad cells — the deepened ring is what removes them.)
        // Exercised directly on the slice: this makes no claim about ring depth (that is the
        // shell's job), only that the cap is not the limiter once the samples are there.
        const WIDTH: usize = 300;
        let full: Vec<u32> = vec![CEILING; WIDTH * 2];
        let s: Vec<char> = sparkline(&full, SparkStyle::Braille, WIDTH, true)
            .chars()
            .collect();
        assert_eq!(s.len(), WIDTH, "the long slice fills exactly `width` cells");
        assert!(
            s.iter().all(|&c| c == '\u{28FF}'),
            "every cell carries real busy data — no baseline pad"
        );
    }

    #[test]
    fn width_policy_shows_the_newest_samples() {
        // Oldest-left, newest-fit: a window wider than the column drops the oldest samples.
        // Two ramp cells fit; the two NEWEST (busy) samples win over the older idle ones.
        let s = sparkline(&[0, 0, CEILING, CEILING], SparkStyle::Block, 2, false);
        assert_eq!(s, "▇▇");
    }

    // ---- Higher resolution ---------------------------------------------------

    #[test]
    fn default_style_is_block() {
        assert_eq!(DEFAULT_SPARK_STYLE, SparkStyle::Block);
    }

    #[test]
    fn braille_packs_two_samples_per_cell() {
        // A single Braille cell distinguishes its two sub-columns: [idle, busy] lights ONLY
        // the right bar (the newer sample), leaving the left sub-column dark.
        // The stopped path keeps the idle (left) sub-column dark; the alive baseline would
        // light it, so this packing assertion uses `false`.
        let s = sparkline(&[0, CEILING], SparkStyle::Braille, 1, false);
        assert_eq!(s.chars().count(), 1, "two samples pack into one cell");
        let dots = braille_dots(s.chars().next().unwrap());
        let left_mask = BRAILLE_LEFT.iter().fold(0u8, |a, &b| a | b);
        let right_mask = BRAILLE_RIGHT.iter().fold(0u8, |a, &b| a | b);
        assert_eq!(dots & left_mask, 0, "the idle (left) sub-column is dark");
        assert_eq!(
            dots & right_mask,
            right_mask,
            "the busy (right) sub-column is full"
        );
    }

    // ---- Degradation ladder + no leak ----------------------------------------

    #[test]
    fn block_uses_only_block_ramp() {
        let s = sparkline(&[0, 250, 500, 750, CEILING], SparkStyle::Block, 5, false);
        assert!(s.chars().all(|c| BLOCK_RAMP.contains(&c)), "got {s:?}");
    }

    #[test]
    fn ascii_ramp_is_the_monotonic_glyphs() {
        // The fixed fallback ramp is `.-+#` — length 4, exact order, all distinct
        // (monotonic in both height and ink so a rising series reads as a ramp).
        assert_eq!(ASCII_RAMP, ['.', '-', '+', '#']);
        let mut sorted = ASCII_RAMP.to_vec();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            ASCII_RAMP.len(),
            "every ramp glyph is distinct"
        );
    }

    #[test]
    fn from_token_maps_the_three_tokens() {
        // The sole token table maps the three bare lowercase words and rejects
        // anything else — case-sensitive, no fuzzy matching.
        assert_eq!(SparkStyle::from_token("block"), Some(SparkStyle::Block));
        assert_eq!(SparkStyle::from_token("braille"), Some(SparkStyle::Braille));
        assert_eq!(SparkStyle::from_token("ascii"), Some(SparkStyle::Ascii));
        for bad in ["fancy", "Block", "BLOCK", ""] {
            assert_eq!(SparkStyle::from_token(bad), None, "{bad:?} is not a token");
        }
    }

    #[test]
    fn ascii_uses_only_ascii_ramp() {
        let s = sparkline(&[0, 250, 500, 750, CEILING], SparkStyle::Ascii, 5, false);
        assert!(s.chars().all(|c| ASCII_RAMP.contains(&c)), "got {s:?}");
    }

    #[test]
    fn braille_uses_only_braille_block() {
        // Every emitted code point is a Braille scalar — no block/ASCII glyph can leak in.
        let s = sparkline(
            &[0, 250, 500, 750, CEILING, 0],
            SparkStyle::Braille,
            8,
            false,
        );
        assert!(
            s.chars().all(|c| (0x2800..=0x28FF).contains(&(c as u32))),
            "got {s:?}"
        );
    }

    #[test]
    fn every_style_is_single_cell() {
        // Each output char is one BMP scalar (≤ 3 UTF-8 bytes), no combining/variation
        // selector — the width-stability guarantee the table alignment relies on.
        let counts = [0, 250, 500, 750, CEILING];
        for style in [SparkStyle::Braille, SparkStyle::Block, SparkStyle::Ascii] {
            for c in sparkline(&counts, style, 8, false).chars() {
                assert!(c.len_utf8() <= 3, "{c:?} ({style:?}) is a single BMP cell");
            }
        }
    }

    // ---- Window / scaling anchors --------------------------------------------

    #[test]
    fn fully_busy_reads_high() {
        // The addendum's core fix: an all-CEILING window must NOT collapse to the lowest
        // glyph — it reads sustained-high. Asserted on the default (Block) and on Braille
        // to prove the ladder shares the absolute rule.
        let busy = [CEILING; 16];
        let uni = sparkline(&busy, SparkStyle::Block, 8, false);
        assert!(
            uni.chars().all(|c| c == '▇'),
            "fully busy is top block: {uni:?}"
        );
        assert!(
            !uni.chars().any(|c| c == '▁'),
            "not the flat lowest baseline"
        );
        // Holds on both liveness paths: a CEILING sample clamps to a full bar either way.
        for alive in [false, true] {
            let bra = sparkline(&busy, SparkStyle::Braille, 8, alive);
            assert!(
                bra.chars().all(|c| c == '\u{28FF}'),
                "fully busy fills every Braille dot ({alive}): {bra:?}"
            );
        }
    }

    #[test]
    fn idle_reads_low() {
        // A STOPPED all-idle window reads quiet: the lowest block glyph, or blank Braille
        // cells.
        let idle = [0; 16];
        let uni = sparkline(&idle, SparkStyle::Block, 8, false);
        assert!(
            uni.chars().all(|c| c == '▁'),
            "idle is the lowest block: {uni:?}"
        );
        let bra = sparkline(&idle, SparkStyle::Braille, 8, false);
        assert!(
            bra.chars().all(|c| c == '\u{2800}'),
            "stopped idle is blank Braille: {bra:?}"
        );
    }

    #[test]
    fn idle_to_busy_is_a_rising_edge() {
        // A window spanning idle→busy shows low cells then high cells, left→right.
        let counts = [0, 0, 0, 0, 0, 0, 0, 0, CEILING, CEILING, CEILING, CEILING];
        // Block: the first cells are the lowest glyph, the last the highest.
        let uni: Vec<char> = sparkline(&counts, SparkStyle::Block, 12, false)
            .chars()
            .collect();
        assert_eq!(uni[0], '▁', "leads low");
        assert_eq!(*uni.last().unwrap(), '▇', "ends high");
        assert!(
            uni.iter().position(|&c| c == '▇') > uni.iter().position(|&c| c == '▁'),
            "the rising edge runs left→right: {uni:?}"
        );
        // Braille: the first cell is blank (idle), the last is full (busy).
        let bra: Vec<char> = sparkline(&counts, SparkStyle::Braille, 6, false)
            .chars()
            .collect();
        assert_eq!(bra[0], '\u{2800}', "leads blank");
        assert_eq!(*bra.last().unwrap(), '\u{28FF}', "ends full");
    }

    #[test]
    fn saturation_clamps_above_ceiling() {
        // A magnitude far above the ceiling (a long fire spanning many cadences) saturates
        // the top level without panic or overflow — it does not wrap to a low glyph.
        assert_eq!(sparkline(&[u32::MAX], SparkStyle::Block, 1, false), "▇");
        assert_eq!(sparkline(&[u32::MAX], SparkStyle::Ascii, 1, false), "#");
        assert_eq!(
            sparkline(&[u32::MAX, u32::MAX], SparkStyle::Braille, 1, false),
            "\u{28FF}"
        );
    }

    // ---- The alive baseline gate, short-fire floor, and lane fill ----

    /// The bottom (baseline) dots of a Braille cell: dot 7 (left, `0x40`) | dot 8 (right,
    /// `0x80`). An alive cell lights both; a broken low line lights only one (or neither).
    const BASELINE_DOTS: u8 = 0x40 | 0x80;

    #[test]
    fn alive_idle_is_a_continuous_low_line() {
        // An alive idle cell is the baseline low line `⣀` (U+28C0, both bottom dots),
        // not a blank cell.
        assert_eq!(sparkline(&[0, 0], SparkStyle::Braille, 1, true), "\u{28C0}");
        // Across a busy/idle mixed alive window, every sub-column's bottom dot stays lit —
        // the baseline never breaks under a bar.
        let mixed = [0, CEILING, 0, 0, CEILING, CEILING];
        let s = sparkline(&mixed, SparkStyle::Braille, 8, true);
        for c in s.chars() {
            let dots = braille_dots(c);
            assert_eq!(
                dots & BASELINE_DOTS,
                BASELINE_DOTS,
                "both baseline dots stay lit in {c:?}"
            );
        }
    }

    #[test]
    fn alive_baseline_does_not_break_under_a_bar() {
        // A full left bar over a baseline-right is `⣇` (U+28C7) — the right baseline
        // dot is still lit, NOT `⡇` (U+2847, a broken baseline under the rising left bar).
        assert_eq!(
            sparkline(&[CEILING, 0], SparkStyle::Braille, 1, true),
            "\u{28C7}"
        );
    }

    #[test]
    fn tiny_busy_sample_is_a_notch_above_baseline() {
        // A 1 ms busy sample on an alive lane is a visible bump — a left bar of height
        // ≥ 2 (the baseline is 1), so its lit left dots strictly contain the baseline dot.
        let s = sparkline(&[1], SparkStyle::Braille, 1, true);
        let dots = braille_dots(s.chars().next().unwrap());
        let left_mask = BRAILLE_LEFT.iter().fold(0u8, |a, &b| a | b);
        let lit_left = dots & left_mask;
        let baseline_left = BRAILLE_LEFT[0]; // the bottom (baseline) left dot
        assert_eq!(
            lit_left & baseline_left,
            baseline_left,
            "baseline dot is lit"
        );
        assert!(
            lit_left & !baseline_left != 0,
            "a tiny fire lights a dot ABOVE the baseline: {s:?}"
        );
    }

    #[test]
    fn stopped_idle_renders_blank() {
        // The same idle window the alive path renders as a baseline is BLANK on
        // the stopped path — the liveness gate, one input two outputs.
        assert_eq!(
            sparkline(&[0, 0], SparkStyle::Braille, 1, false),
            "\u{2800}"
        );
        assert_eq!(sparkline(&[0, 0], SparkStyle::Braille, 1, true), "\u{28C0}");
    }

    #[test]
    fn alive_lane_pads_to_full_width() {
        // A short ring on an alive lane fills the full Activity width — leading cells
        // are the baseline pad (older-left), the trailing cell carries the busy bar (real
        // data newest-right).
        let s: Vec<char> = sparkline(&[CEILING, CEILING], SparkStyle::Braille, 8, true)
            .chars()
            .collect();
        assert_eq!(s.len(), 8, "the lane fills the whole width: {s:?}");
        for c in &s[..7] {
            assert_eq!(*c, '\u{28C0}', "leading cells are the baseline pad");
        }
        assert_eq!(s[7], '\u{28FF}', "the newest cell carries the busy bar");
        // The gate: a stopped short lane is NOT padded — it keeps its shorter cell count.
        assert_eq!(
            sparkline(&[CEILING, CEILING], SparkStyle::Braille, 8, false)
                .chars()
                .count(),
            1,
            "a stopped short lane stays short"
        );
    }

    // ---- stopped-path short-fire floor (the card: any busy bin lights ≥ 1 dot) ----

    /// The lit dots of `cell` in each Braille sub-column, for asserting per-bin lighting.
    fn left_right_dots(cell: char) -> (u8, u8) {
        let dots = braille_dots(cell);
        let left_mask = BRAILLE_LEFT.iter().fold(0u8, |a, &b| a | b);
        let right_mask = BRAILLE_RIGHT.iter().fold(0u8, |a, &b| a | b);
        (dots & left_mask, dots & right_mask)
    }

    #[test]
    fn stopped_straddling_short_fire_never_vanishes() {
        // A 180 ms fire whose start offset sweeps across a 1 s tick splits into a
        // `(left, right)` pair of sub-bins. Whatever the phase, a stopped cell must light
        // every sub-column carrying busy time — the dropout the card reported.
        for left in (0..=180).rev().step_by(20) {
            let right = 180 - left;
            let cell = sparkline(&[left, right], SparkStyle::Braille, 1, false)
                .chars()
                .next()
                .unwrap();
            assert_ne!(
                braille_dots(cell),
                0,
                "({left},{right}) lights at least one bin"
            );
            let (lit_left, lit_right) = left_right_dots(cell);
            if left > 0 {
                assert_ne!(lit_left, 0, "({left},{right}) left bin floors to ≥ 1 dot");
            }
            if right > 0 {
                assert_ne!(lit_right, 0, "({left},{right}) right bin floors to ≥ 1 dot");
            }
        }
    }

    #[test]
    fn stopped_tiny_busy_sample_renders() {
        // A 1 ms fire wholly inside a bin rendered 0 dots before the floor; now the
        // lone sample fills the left sub-column with ≥ 1 dot.
        let cell = sparkline(&[1], SparkStyle::Braille, 1, false)
            .chars()
            .next()
            .unwrap();
        assert_ne!(braille_dots(cell), 0, "a tiny stopped fire is not blank");
        let (lit_left, _) = left_right_dots(cell);
        assert_ne!(
            lit_left, 0,
            "the 1 ms fire floors the left sub-column to ≥ 1 dot"
        );
    }

    #[test]
    fn stopped_idle_does_not_floor() {
        // The floor keys on busy > 0, never on liveness. A genuinely idle stopped lane
        // stays blank (the alive path is the baseline `⣀`, proving the gate).
        assert_eq!(
            sparkline(&[0, 0], SparkStyle::Braille, 1, false),
            "\u{2800}"
        );
        assert_eq!(sparkline(&[0, 0], SparkStyle::Braille, 1, true), "\u{28C0}");
        // Per-bin: a mixed `[0, 1]` stopped cell lights ONLY the right sub-column — the idle
        // half stays dark while the 1 ms half floors.
        let cell = sparkline(&[0, 1], SparkStyle::Braille, 1, false)
            .chars()
            .next()
            .unwrap();
        let (lit_left, lit_right) = left_right_dots(cell);
        assert_eq!(lit_left, 0, "the idle (left) bin stays dark");
        assert_ne!(lit_right, 0, "the 1 ms (right) bin floors to ≥ 1 dot");
    }

    #[test]
    fn stopped_floor_does_not_flatten_the_ramp() {
        // The floor lifts only the bottom non-zero bin; above it the five-level
        // magnitude scale is preserved (monotonic, and CEILING fills the sub-column).
        let left_dots = |ms: u32| {
            let cell = sparkline(&[ms], SparkStyle::Braille, 1, false)
                .chars()
                .next()
                .unwrap();
            left_right_dots(cell).0.count_ones()
        };
        let (lo, mid, hi) = (left_dots(125), left_dots(500), left_dots(CEILING));
        assert!(
            lo <= mid && mid <= hi,
            "the ramp stays monotonic: {lo} {mid} {hi}"
        );
        let left_mask = BRAILLE_LEFT.iter().fold(0u8, |a, &b| a | b);
        assert_eq!(
            hi,
            left_mask.count_ones(),
            "CEILING fills the left sub-column"
        );
    }

    // ---- the magnitude floor across every style (the card: ms > 0 ⇒ ≥ 1) ---------

    #[test]
    fn every_style_floors_a_nonzero_sample_above_idle() {
        // The floor is a style-independent magnitude rule keyed on `ms > 0`. For
        // every style, `0 ms` renders the idle glyph and `1 ms` renders strictly above
        // it — the table-driven proof whose absence let the bug ship in the ramps.
        // Braille is the stopped path (`alive = false`): idle `U+2800` blank, floor `U+2840`
        // (one left dot). The missing test that let block/ascii ship without the floor.
        for (style, idle, floor) in [
            (SparkStyle::Block, "▁", "▂"),
            (SparkStyle::Ascii, ".", "-"),
            (SparkStyle::Braille, "\u{2800}", "\u{2840}"),
        ] {
            assert_eq!(
                sparkline(&[0], style, 1, false),
                idle,
                "{style:?}: 0 ms renders the idle glyph"
            );
            let busy = sparkline(&[1], style, 1, false);
            assert_eq!(busy, floor, "{style:?}: 1 ms floors to the second level");
            assert_ne!(busy, idle, "{style:?}: 1 ms renders strictly above idle");
        }
    }

    #[test]
    fn block_window_floors_and_stays_monotonic() {
        // A `[0, 1, 84, 500, 1000]` window on the Block ramp is monotonically
        // non-decreasing in ramp index, `0 → ▁` (idle), `1 → ▂` (floor).
        let chars: Vec<char> = sparkline(&[0, 1, 84, 500, CEILING], SparkStyle::Block, 5, false)
            .chars()
            .collect();
        let idx = |c: char| BLOCK_RAMP.iter().position(|&r| r == c).unwrap();
        let indices: Vec<usize> = chars.iter().map(|&c| idx(c)).collect();
        assert!(
            indices.windows(2).all(|w| w[0] <= w[1]),
            "non-decreasing ramp indices: {indices:?}"
        );
        assert_eq!(chars[0], '▁', "0 ms is the idle glyph");
        assert_eq!(chars[1], '▂', "1 ms floors to the second glyph");
    }

    #[test]
    fn ascii_window_floors_and_stays_monotonic() {
        // The same window on the ASCII ramp `.-+#`, `0 → .` (idle), `1 → -` (floor).
        let chars: Vec<char> = sparkline(&[0, 1, 84, 500, CEILING], SparkStyle::Ascii, 5, false)
            .chars()
            .collect();
        let idx = |c: char| ASCII_RAMP.iter().position(|&r| r == c).unwrap();
        let indices: Vec<usize> = chars.iter().map(|&c| idx(c)).collect();
        assert!(
            indices.windows(2).all(|w| w[0] <= w[1]),
            "non-decreasing ramp indices: {indices:?}"
        );
        assert_eq!(chars[0], '.', "0 ms is the idle glyph");
        assert_eq!(chars[1], '-', "1 ms floors to the second glyph");
    }

    // ---- updated existing tests (visible absolute-scaling change, ADR-0036) -------

    #[test]
    fn a_near_idle_busy_sample_floors_to_the_second_glyph() {
        // Re-anchored to the magnitude floor: a single near-idle BUSY sample (42 ms ≪ ceiling,
        // which `level` rounds to 0) floors to the ramp's second glyph — the bottom glyph
        // (`▁` / `.`) is now idle-only, reserved for a genuinely `0 ms` sample.
        assert_eq!(sparkline(&[42], SparkStyle::Block, 1, false), "▂");
        assert_eq!(sparkline(&[42], SparkStyle::Ascii, 1, false), "-");
    }

    #[test]
    fn all_equal_low_is_a_flat_low_baseline() {
        // Equal LOW busy samples read as a flat baseline at the FLOOR (`▂`), not the idle
        // glyph — the magnitude floor lifts every non-zero sample off the bottom band. (A
        // uniformly-busy window reads high instead — see `fully_busy_reads_high`.)
        assert_eq!(sparkline(&[5, 5, 5], SparkStyle::Block, 3, false), "▂▂▂");
    }

    #[test]
    fn min_and_max_saturate_the_ramp_ends() {
        // Absolute ends: idle is the lowest glyph, the busy ceiling the highest.
        let s = sparkline(&[0, CEILING], SparkStyle::Block, 2, false);
        let chars: Vec<char> = s.chars().collect();
        assert_eq!(chars[0], '▁');
        assert_eq!(chars[1], '▇');
    }

    #[test]
    fn intermediate_values_clamp_into_range() {
        // A mid magnitude lands on a mid glyph, never out of the ramp's index range.
        let s = sparkline(&[0, CEILING / 2, CEILING], SparkStyle::Block, 3, false);
        let chars: Vec<char> = s.chars().collect();
        assert_eq!(chars.len(), 3);
        assert_eq!(chars[0], '▁');
        assert_eq!(chars[2], '▇');
        assert!(BLOCK_RAMP.contains(&chars[1]));
    }

    #[test]
    fn ascii_style_uses_the_ascii_ramp_only() {
        let s = sparkline(&[0, 100, 400, 700, CEILING], SparkStyle::Ascii, 8, false);
        assert!(s.chars().all(|c| ASCII_RAMP.contains(&c)));
    }
}
