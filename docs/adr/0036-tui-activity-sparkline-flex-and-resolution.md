# ADR-0036 — TUI activity sparkline: flexible width, higher resolution, absolute scaling

Status: accepted, **superseded by
[ADR-0070](0070-next-column-supersedes-activity-sparkline.md)** (the Activity
sparkline is retired for the `Next` column). 2026-06-30. **Revised 2026-06-30**
(§B, §C, and the rejected
"forced single bottom-dot floor" entry): the blank-idle-cell rule is reversed to a
**liveness-gated baseline** — an *alive* service's idle Braille cell now renders a low line,
a non-zero busy sample sits ≥ 1 notch above it, and an under-filled alive lane is
baseline-padded to the full Activity width; a *stopped/dead* service still renders blank.
The accompanying sampling fix (a monotonic busy-time accumulator, so a sub-cadence fire is
no longer dropped) lives in the model and does not change this ADR's scaling rule. Reworks
the list's **Activity** sparkline (origin
[ADR-0024](0024-interactive-tui-dashboard.md)) so it fills the column it is given, packs
more datapoints per cell, and reads honestly under sustained busy/idle: a wider column
draws a wider chart, a new high-resolution **Braille** glyph style becomes the default,
and the per-sample scaling is **absolute** against a fixed busy ceiling rather than
relative to the window's own min/max. Lands entirely inside `afkd-tui`. Pairs with the
info-view work ([ADR-0030](0030-tui-info-view.md)/[ADR-0034](0034-tui-info-view-timing-and-trigger-detail.md)),
which it does not touch.

**Preserves** the [ADR-0024](0024-interactive-tui-dashboard.md) boundary: `sparkline.rs`
and `layout.rs` stay **pure, total** functions over samples — no TTY, no clock, no
`ratatui` type. The resolved column width enters the core as **data** (a `usize`), not as
a terminal probe.

## Context

The Activity column is meant to be an at-a-glance, comparable time series of each
service's busy/idle activity. It failed at that for the realistic afkd workload (a
service idle for tens of seconds, then busy for minutes): the chart "just shows a bump
here and there" and otherwise reads flat. Three causes compounded:

1. **Width pinned to the sample ring.** One glyph per retained sample fixed the string
   width at `RING_CAPACITY` (24), regardless of the Activity column's actual width — even
   though that column is the table's single flex sink (`Constraint::Min(12)`).
2. **Low resolution.** One datapoint per cell; 7 block levels (`▁▂▃▄▅▆▇`), 4 ASCII (`.:-=`).
3. **Short, window-relative window.** Samples land every 1 s (`SAMPLE_CADENCE`) into the
   24-slot ring (~24 s of history), and glyph heights were scaled relative to the *min/max
   of those 24 samples*. A uniformly idle (all 0) **or** uniformly busy (all ~1000 ms)
   window was "all-equal", which the old "all-equal ⇒ lowest glyph" rule rendered as a
   flat baseline **either way** — movement appeared only in the 1–2 s straddling a
   transition.

## Decision

### A. Width policy — the shell resolves the flex width and threads it in as data

The Activity column's real width is only known at render time in the shell, where ratatui
resolves the lone `Constraint::Min` against the terminal width and the other columns. But
it is a deterministic function of inputs the shell already has, so the shell computes it
as data and passes it down — no `ratatui`/TTY type enters the core:

- `list_view` gains an `activity_width: usize`; `sparkline` gains a `width: usize`.
- The fixed list column widths are named consts (`INDEX`/`STATE`/`TRIGGER`/`RUNS`/`FAILS`/
  `ELAPSED`), shared by the `widths` array in `render_list` and the width arithmetic, so
  they cannot drift.
- `service_col_width(model)` (content-sized, computed over `visible_cards()`, with the
  quitting stale/orphan suppression mirrored) and `activity_col_width(term_w, service_w)`
  are pure helpers. The activity width is `term_w − (border + selection marker +
  column-spacing + fixed columns + service width)`, saturating. Because Activity is the
  **sole** `Min` column and every other column is a fixed `Length`, ratatui resolves it to
  exactly that remainder — calibrated cell-for-cell against a real `TestBackend` render
  (`activity_column_fills_available_width`). On a terminal too narrow for the budget,
  ratatui squeezes columns; the string and the cell may then differ by a few cells — a
  documented, panic-free edge, consistent with the tiny-width total-function case.
- **The renderer shows the newest samples that fit:** `width` cells, consuming
  `width × samples_per_cell` samples (2 for Braille, 1 for Unicode/Ascii), oldest-left.
  `width == 0` or empty input ⇒ the empty string. **Fewer samples ⇒ fewer cells now applies
  only to a stopped lane** — an under-filled **alive** Braille lane is left-padded with
  baseline cells (older-left) out to the full Activity width, so the real samples stay
  newest-right and the column always fills (revised 2026-06-30; see §C).

### B. Glyph scheme + the degradation ladder

A new `SparkStyle::Braille` (`U+2800`–`U+28FF`) packs **two** adjacent samples per cell as
two vertical bars of 0–4 dots (2 sub-columns × 4 dot-rows) — effective resolution of 2
datapoints/cell, above the prior 1. Braille is a single BMP code point with no variation
selector, rendered EAW-narrow on non-CJK terminals, so it is **width-stable**.

**Liveness-gated baseline (revised 2026-06-30).** The Braille rendering now gates on whether
the service is **alive** (its display badge is `Starting`/`Idle`/`Busy`/`Stopping`, via
`Badge::is_alive`):

- An **alive** service reserves the bottom dot of every sub-column as a baseline floor, so
  its idle cell is a low line `U+28C0` (not blank), the baseline is continuous across the
  whole column (it never breaks under a rising bar), and any non-zero busy sample sits
  **≥ 1 notch above** the baseline — so a fire shorter than one cadence is still a visible
  bump, not level 0. Busy resolution narrows to three heights above the baseline (the
  `level(ms,4)+2` mapping, clamped to a full bar) — an accepted cost of reserving the
  baseline dot.
- A **stopped/dead** service (`Stopped`/`Crashed`/`Exiting`) keeps the original behaviour:
  an idle sample (`0 ms`) lights no dots, so its idle cell is a blank `U+2800` and it uses
  the full five-level `level(ms,5)` scale for busy samples.

So **"stopped reads quiet; alive-idle reads a low line."** This reverses the original
blank-idle-everywhere rule (recorded below under rejected alternatives), keeping the
honesty of a quiet *stopped* column while giving a live service a continuous baseline the
eye can track activity against.

**Short-fire floor — a style-independent magnitude rule (clarified 2026-07-13).** Any
sample with busy time `> 0` renders **at least the lowest non-zero level of its ramp, in
every style** (Braille, Block, ASCII); `0 ms` is the only input that renders the
bottom/blank idle glyph (`U+2800` / `▁` / `.`). The floor keys on magnitude (`ms > 0`),
not on liveness or glyph style — it lives in one place (`busy_level`) that both the ramps
and the Braille stopped path call. It is **orthogonal** to the alive/stopped baseline gate
above: the baseline low line is a Braille-only presentational rule layered on top, whereas
the floor applies to every style. (This corrects an earlier scoping bug where the ramp
styles dropped a sub-84 ms Block / sub-167 ms ASCII fire to the idle glyph while only
Braille honoured the floor.)

The ring stores per-interval busy time in ms with a **1 ms floor on any non-zero delta**
(`sample_activity`), so a real-but-sub-ms interval registers as `1` rather than truncating
to `0` and vanishing before the render-side floor — matching the render floor. A genuinely
idle interval (zero delta) still stores `0`.

`DEFAULT_SPARK_STYLE = SparkStyle::Braille` becomes the unconditional hardcoded default,
replacing every `SparkStyle::Unicode` literal — exactly as the previous default was
hardcoded. **No runtime terminal-capability detection is added** (out of scope): a
terminal lacking Braille coverage shows tofu for the Activity column, matching today's
reality (the prior `Unicode` default was likewise unconditional, with a dormant `Ascii`
variant nothing ever selected). Both `Unicode` (block ramp) and `Ascii` (4-glyph) remain
correct, width-stable, non-leaking renderers — every emitted glyph stays within its own
block, so no high-res glyph can appear in the block/ASCII output and vice-versa — forming
an available **high-res → block → ASCII** ladder a future task or config could select
among. `NO_COLOR` (the orthogonal `color: bool`) is untouched.

### C. Window + scaling — longer window, absolute scale

- **`RING_CAPACITY` 24 → 256** (~4¼ min at the 1 s cadence): long enough that several
  fires/idle gaps are visible, and dense enough to fill a Braille column up to 128 cells.
  The ring stays a plain bounded window — capacity change only, no `FireRing`/`Ring`
  redesign. ~1 KB/card extra, negligible. The concrete 256 is fixed here, not configurable.
  The full-width fill for an **alive** lane is guaranteed by **baseline padding** (§A/§B),
  not ring depth (revised 2026-06-30): padding is width-independent, so it fills any column
  on any terminal — including an ultrawide one no fixed ring depth could cover — and also
  fixes the early-session short lane. The ring stays 256.
  **Revised again 2026-06-30:** the ring is no longer a fixed 256 — its capacity now
  **tracks the Activity column width** (`ring_capacity_for` = `2 × activity_cells`, the
  `width × samples_per_cell` a full Braille column consumes), with **256 as the floor** (the
  minimum window a narrow terminal keeps), grown high-water shell-side each frame and applied
  uniformly to every card (`set_ring_capacity`). This deepens the *real history* so it can
  reach the whole column once samples accrue. The baseline padding above is **retained and
  unchanged**: the two are complementary — ring depth fills the column with real data once
  samples accrue, the pad fills it meanwhile (the refill window after a resize) and on a still
  short early-session lane. A wide terminal therefore holds a history window longer than the
  256-sample minimum.
- **Absolute scaling against a fixed busy ceiling.** `BUSY_CEILING_MS = 1000` (one
  `SAMPLE_CADENCE` worth of busy time): a sample of `0` ms reads lowest, one at or above
  the ceiling reads highest (saturated), linear between. A fully-busy window now reads
  sustained-high, an idle→busy window shows a rising edge, and an idle window reads low —
  the three named anchors. The ceiling lives in the pure `sparkline.rs` (which must not
  import the shell); the `cadence_matches_busy_ceiling` drift-guard test pins it to
  `SAMPLE_CADENCE.as_millis()`.

This **explicitly resolves the relative-vs-absolute contradiction**: ADR-0024's "all-equal
⇒ flat baseline at the lowest glyph" constraint is intentionally abandoned for the activity
chart, because a uniformly-busy window is "all-equal" yet must read high. Activity is the
**only** `sparkline` caller, so the single function is redefined (not split into a relative
+ absolute mode — that would be dead weight with no relative caller), and the existing
sparkline tests that encoded the relative-flat-baseline contract are updated **visibly**
(e.g. `[0, CEILING]` ⇒ ramp ends; `[5, 5, 5]` reads a low *flat* line at the busy floor
`▂` because the *magnitude* is low, not because the window is uniform — and above the idle
glyph, since every sample is busy: see the short-fire floor in §B).

## Consequences

- The Activity column now uses the width it is given, tracks ~4¼ min of history at 2
  datapoints/cell, and reads sustained-high for a sustained fire — the original symptom is
  fixed. Heavy-TDD: the width-policy, glyph, scaling-anchor, and totality tests landed as
  failing tests before the implementation; the changed relative-scaling tests were updated
  in the same change.
- The pure core stays total (width 0, empty/odd slices, any `u32`, any style — no panic, no
  out-of-range index) and clock-/TTY-/`ratatui`-free.
- A Braille-incapable terminal shows tofu for the column (accepted; the ladder and a future
  selector remain available). The hand-computed flex width can drift from ratatui's
  resolution only if the reserved-cell terms are wrong — the `TestBackend` calibration test
  guards exactly that.

## Alternatives rejected

- **Rendering the activity cell shell-side** instead of threading the width into the pure
  renderer — would move string-building out of the pure layer, against the ADR-0024
  separation.
- **A separate `relative`/`absolute` scaling mode** keeping the old function and tests —
  pure dead weight, since no relative caller exists.
- **A forced single bottom-dot floor for idle Braille cells** — originally rejected ("adds
  noise and muddies the idle/near-idle boundary; the blank idle cell is more honest").
  **Adopted on revision (2026-06-30)**, but *gated on liveness* rather than forced
  everywhere: an **alive** service gets the baseline floor (a continuous low line, plus a
  short-fire floor so any non-zero fire is a visible bump, plus baseline padding to fill the
  lane); a **stopped/dead** service keeps the honest blank idle cell. The original honesty
  concern is preserved exactly where it applies (a quiet, not-running service), while a live
  service gains a baseline to read activity against — a deliberate, sanctioned reversal of
  the narrow original rejection (see §B).
- **Runtime capability detection / per-terminal style selection** — explicitly out of
  scope; the high-res style is the unconditional default, exactly as before.
- **Threading the busy ceiling from the shell through `list_view`** — more plumbing for a
  value fixed by this ADR; the drift-guard test covers the cross-layer duplication instead.
