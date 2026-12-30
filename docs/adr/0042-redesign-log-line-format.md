# ADR-0042 — Redesign the log line format

Status: accepted; **implemented**. A redesign of the per-line format
the interactive TUI log view renders — a **time-only** stamp, **no service name**,
**natural-width** `[...]` tags, a **day-change marker**, and **wrapping instead of
truncation** — with the scroll/viewport math corrected to count the physical rows a
wrapped line occupies. The headless stream is settled too (it keeps its date and
`[service]` label). This was a **design-only** record at authoring — the ADR came
first, the implementation later. It settles the format, the day-marker storage question, the
headless-vs-TUI split, the wrapping geometry, and the sanitize→wrap ordering, and
prescribes a red-first TDD plan, so the follow-up implementation opens no new
design question.

**Builds on [ADR-0027](0027-log-capture-seam.md)** (the `LogSink` seam and the
per-service ring the TUI renders), **[ADR-0024](0024-interactive-tui-dashboard.md)**
/ **[ADR-0025](0025-tui-list-view.md)** (the pure view-model core with a thin
`crossterm`/`ratatui` shell, no TTY type in the core), **[ADR-0035](0035-stream-child-output-to-service-log.md)**
(the `[<source>]` tag rendered by `prefix::source_prefix`, sharing the narration
column), and **[ADR-0039](0039-dsl-control-flow-if-not-else-fail.md)** (the
`Step::Fail` that carries the failing step's source `file:line`). It **references**
the already-landed `sanitize()` (`crates/tui/src/logsink.rs:101`)
to pin the sanitize→wrap ordering; it does **not** re-specify or change
it. **No code, config, or test is changed by this ADR** — every source site below
is *situated* (named, with what it must become), never edited; the only tree change
beyond this record is its `docs/adr/README.md` index row.

---

## Context

The interactive log view (`afkd run -i`, then `l` on a service) renders a
per-service ring of captured lines. It spends horizontal width on three columns the
operator already has, and it *loses* information it should keep:

- A per-line **date + time** stamp: the fixed 19-byte `yymmdd hh:mm:ss.sss` that
  `StampTime::format` (`crates/engine/src/logclock.rs:57`) renders and
  `StampingSink` (`crates/engine/src/log.rs:121`) prepends at the capture boundary.
  In a per-service view every line shares the same date; repeating it on each row
  buys nothing.
- The **service name**: a padded `[name]` column whose width was sized to the
  *longest* service name across the whole config (`LinePrefix::aligned`,
  `crates/system/src/prefix.rs:39`). But the log view is already per-service — you
  selected which service you are watching, and its header carries the name — so the
  column is pure redundancy, and the cross-service padding wastes even more.
- A fixed-width padded **tag**: `narrate::tag` (`crates/engine/src/narrate.rs:28`)
  renders `[ RUN ]` at width 5 so the message text after every tag begins in the
  same column. That alignment column is width the message could use.

Meanwhile long lines are **truncated**: `truncate_chars` (`crates/tui/src/logview.rs:152`)
cuts to a character count and appends `…`, so content past the terminal width
silently disappears. And a bare time-only stamp — the width we want to reclaim to —
is **ambiguous across midnight**: `17:42` could be either of two days.

The redesign reclaims the three redundant columns, replaces truncation with
wrapping so the full text is always legible, and adds a day-change marker so the
time-only stamp stays unambiguous. The scroll/viewport math must then count
**physical rows** (a wrapped line occupies several), not logical lines. This ADR
recorded that settled design; the code landed later.

---

## Decision Drivers

- **Reclaim width the operator already has.** Per-line date, service name, and the
  padded tag column are all redundant in a per-service view; spending width on them
  is the problem to fix.
- **Never lose content.** Truncation silently drops text; wrapping keeps every
  glyph. This is the load-bearing legibility win.
- **Disambiguate the time-only stamp.** A day marker must resolve the midnight
  ambiguity a time-only stamp introduces — and keep resolving it after eviction.
- **Keep the engine seam pure.** `StampTime`/`LogClock` and `narrate::tag` name no
  OS and no vendor (ADR-0024/0027); the render *policy* split must live at
  per-surface wiring, not by pushing a display concern into the engine or the
  headless path.
- **Keep the ring format-free.** The captured ring is shared by the headless
  `StdioSink` and the TUI `ChannelLogSink`; a TUI-only display artifact must not be
  baked into the shared capture boundary.
- **Pure, testable view.** The layout stays a pure function of (lines, width) with
  no TTY type in the core (ADR-0025), so every rule below is unit-testable against a
  fixed input.

---

## Decision — the exact format (with a worked before/after render)

These rules are pinned verbatim so the implementer decides nothing.

- **Timestamp: `HH:MM:SS.mmm`, exactly 12 display columns.** Milliseconds are
  **retained** — agent output arrives in fast bursts where sub-second ordering
  matters. This replaces today's 19-byte `yymmdd hh:mm:ss.sss`
  (`StampTime::format`, `logclock.rs:57`) *in the TUI view only*; the same
  `StampTime` value feeds it (§Headless vs TUI split).
- **A single space** between each of the three fields:
  `timestamp · label · message`.
- **`[...]` labels, no padding and no alignment.** Agent lines render `[agent_name]`;
  engine narration renders `[RUN]` `[OK]` `[ERR]` `[sbox]` `[if]` `[fail]` at their
  natural width — **not** today's width-5 `[ RUN ]`. This **drops the alignment
  column** that `narrate::tag` (`narrate.rs:28`) and `LinePrefix::aligned`
  (`prefix.rs:39`) produce.
- **No service name** in the TUI log view. The view is already per-service and its
  header shows the name, so the `[service]` segment is dropped on the TUI path.

Worked before/after render (this block is authoritative for the geometry below):

```text
# BEFORE (today, TUI)
260626 17:42:09.123 [selfdev] [ RUN ] run_cmd: cargo test
260626 17:42:09.130 [selfdev] [cargo] running 42 tests, and a very long line th…   (truncated)

# AFTER (TUI)
-- 2026-06-26 --
17:42:09.123 [RUN] run_cmd: cargo test
17:42:09.130 [cargo] running 42 tests, and a very long line that no longer fits
             so it wraps to a second physical row instead of being truncated
17:42:15.880 [OK] run_cmd: cargo test (6.75s)
17:42:16.001 [fail] afkd.conf:42 tests failed
```

Width reclaimed per line: the 8-column `yymmdd `/`.sss`-date prefix drop, the whole
`[selfdev] ` service column, and the two padding spaces inside `[ RUN ]` — all
returned to the message.

---

## Day-change marker — synthesized at render, not stored

**Format.** A single `-- YYYY-MM-DD --` line at the **top of the log** and inserted
wherever the civil day rolls over between two adjacent lines. It disambiguates the
time-only stamp: every visible line's date is readable from the nearest marker
above it.

**Decision: synthesize the marker at render; do not store it as a ring entry.** The
rationale, spelled out because this was a genuine open call:

- **The marker is a TUI-view artifact.** Storing it would have to happen at the
  shared capture boundary — `StampingSink` (`log.rs:121`) — which also feeds the
  headless `StdioSink`. That leaks a display concern into the headless stream and
  the engine, violating the "keep the ring format-free" driver.
- **Synthesizing keeps the ring format-free** and, decisively, **re-emits the
  marker at the ring head after eviction.** This directly resolves the
  "marker eviction re-introduces ambiguity" edge case: because the
  renderer always emits a marker before the first *visible* line, a top-of-window
  marker is present for that line's date no matter which lines have scrolled out of
  the ring. A *stored* marker would evict like any other line, leaving the lines
  below it ambiguous again.
- **Cost, stated honestly.** The renderer must know each stored line's civil date.
  So the captured TUI ring entry carries the **structured `StampTime`** (see
  §Headless vs TUI split), and the pure view emits a `-- YYYY-MM-DD --` row
  (a) before the first visible line and (b) between any two adjacent lines whose
  dates differ.
- **Consequence for scroll accounting.** A synthesized marker is itself a physical
  row. The total physical-row count (scrollbar/range math, §Scroll) must fold in the
  leading marker plus one per rollover across the **whole ring**, not just the
  visible window.

The rejected alternative (store the marker as a ring entry) is simpler for the
renderer — it scrolls and evicts like any line — but bakes a display format into the
shared capture boundary and re-introduces the midnight ambiguity on eviction. Both
costs outweigh the renderer's per-entry-date bookkeeping.

---

## Wrapping, never truncation — geometry pinned

Long lines **wrap**; nothing is ever truncated. This retires `truncate_chars`
(`logview.rs:152`) and its `…` cut.

**Wrapping is by display width**, not char count and not byte length. The semantics
are pinned; the concrete crate/function is deferred (§Deferred):

- **East-Asian-Width wide glyphs count 2 columns.**
- **Combining / zero-width marks count 0 columns.**
- Width is measured over the **already-sanitized** text (§Sanitize→wrap ordering),
  so no escape or control byte can perturb the measurement.

**Continuation geometry** (the worked render above is authoritative):

- The timestamp field is **12 display columns**; one space; the message area begins
  at **0-based column 13** (= timestamp width 12 + 1 space) — where the `[label]`
  sits on the first physical row.
- Continuation rows **aligned-hang at the same indent**: **13 spaces, then the wrapped
  remainder**, with **no marker**, so the continued text resumes at 0-based column 13,
  aligned under the first row's `[label]`.
- The content budget is the **terminal width − 1** — the one-column scrollbar gutter
  (`log_content_width`, `shell.rs:1007`). The first physical row's message budget is
  `W − 13 − (label_display_width + 1)`; each continuation row's budget is `W − 13` (the
  13-column indent). Both describe the same 13-column timestamp-plus-space prefix.
- **No continuation marker.** The aligned indent alone signals the continuation,
  disambiguated for free because the format is timestamp-led: a continuation row leads
  with spaces, a first row with `HH:MM:SS` digits, and a day marker with `-- `.

**Degenerate wrap.** When the terminal is narrower than the 13-column continuation
indent, or a single glyph's display width exceeds the content budget, the geometry
degrades to a **best-effort minimum-one-column hard split** that **never panics and
never loses text**. The ADR states this rather than leaving it to the implementer:
no width, however small, may drop a glyph or overflow a physical row.

---

## Sanitize → wrap ordering

- **Sanitize runs first, at capture.** `sanitize()` (`crates/tui/src/logsink.rs:101`,
  already landed) strips ANSI/CSI sequences and control bytes so
  the stored ring line is printable cells only. It runs inside `ChannelLogSink`
  (`logsink.rs:70`), the one no-bypass inner sink every interactive line passes
  through.
- **Wrap runs later, at render** — in the pure `logview` layer, over the
  already-sanitized stored line. This ordering is exactly *why* display width is
  well-defined: an escape or embedded control byte can no longer perturb the column
  count, because it was removed before the line was stored.

This ADR only **references** the landed sanitizer to fix the ordering; it does not
re-specify or change it (that fix is out of scope, ADR-0027).

---

## Headless vs TUI split — headless keeps its date and `[service]`

**Decision: the headless stream keeps BOTH the `[service]` label AND the per-line
date** (`yymmdd hh:mm:ss.sss`) — unchanged. Rationale: the headless stream (the
default `StdioSink`, ADR-0027) interleaves the output of services the operator
*cannot* select between, so per-line service attribution is earned there, and an
unambiguous full timestamp is worth its width in a pipe/file where width is free and
byte-stability is valued. The TUI's reclamation argument (per-service view, header
carries the name) simply does not apply to the interleaved headless stream.

**The one shared consequence that DOES reach headless.** `narrate::tag`
(`narrate.rs:28`) is a single source feeding *both* surfaces. Its `[ RUN ]`→`[RUN]`
unpadding is therefore forced onto headless narration too — headless tags unpad.
The ADR **owns this consequence** explicitly: it is the one place the format change
is not confined to the TUI, and it is accepted.

**Where the divergence lives** — at the **per-surface sink/prefix construction**,
*not* in one shared stamp string, keeping the engine seam OS-free and vendor-blind:

- The per-line civil time is read **once**, at the capture boundary, via the
  `LogClock` seam (`crates/engine/src/logclock.rs`), returning the pure `StampTime`
  value — no OS or vendor named.
- **Headless path:** renders the full `StampTime::format` (the 19-byte date+time)
  and keeps the `[service]` `LinePrefix::aligned` prefix — byte-for-byte as today.
- **TUI path:** carries the **structured `StampTime`** onto the captured ring entry
  (so the pure view can render `HH:MM:SS.mmm` *and* derive day markers by comparing
  adjacent entries' dates) and **drops** the `[service]` segment (the
  `ChannelLogSink` is already service-bound; the view header shows the name). The
  `[source]` / `[RUN]` tags survive because they are appended *after* the
  now-empty service prefix by `source_prefix` (`prefix.rs:75`) / `narrate::tag`.

This is presented as **situating prose** (site → what it becomes), not an edit list:
the engine stays pure — `StampTime` and `LogClock` name no OS or vendor — and the
render *policy* is chosen by the per-surface wiring, which is where a display
decision belongs.

---

## `[fail]` lines carry the conf `file:line`

The `[fail]` narration line renders the failing step's source location:
`[fail] afkd.conf:42 <reason>` (see the worked render above). This ties directly to
**[ADR-0039](0039-dsl-control-flow-if-not-else-fail.md)**, where `Step::Fail`
carries the source `file:line` and its fault message is formatted as
`<file>:<line>: <reason>`. The log view surfaces that same `file:line` at natural
width in the unpadded `[fail]` label line; the ADR pins the render form and cites
ADR-0039 as the source of the location.

---

## Scroll / viewport interaction — physical-row accounting

A wrapped logical line occupies **multiple physical rows**, and a synthesized day
marker is one more physical row. **Every scroll quantity must count physical rows**,
not logical lines: the scroll offset, the viewport height, `top_line`, the
`start–end/total` range label, and the scrollbar thumb geometry.

Situated precisely:

- **`crates/tui/src/logview.rs`** — `log_view` (the layout), `scrollbar` (the thumb
  geometry), and the frozen-anchor / follow semantics in `LogScroll::top_line` /
  `on_evict`.
- **`crates/tui/src/shell.rs`** — `render_log` (`shell.rs:663`), `log_body_height`
  (`shell.rs:1000`), and `log_content_width` (`shell.rs:1007`).

The model the implementer must respect: each ring line expands to
`wrap_rows(line, width)` physical rows (always ≥ 1), plus the marker rows; `total`
is the sum of physical rows over the whole ring; and the frozen-anchor / follow
logic operates in **physical-row space**, not logical-line space. Note the genuine
new coupling: the content width now **feeds wrapping** (not truncation), so `total`
and the scroll math become **width-dependent** — a terminal resize changes the
physical-row count. This is not a regression; truncation merely *hid* the coupling
by discarding the overflow. The implementer must handle it.

---

## Red-first TDD plan (prescribed for the implementer)

The implementation is written **test-first** against the pure view
core (no TTY type, ADR-0025), one first-failing test per moving part. This was a
**prescription in prose** at authoring; the test-first implementation landed later.

- **Time-only stamping** — a fixed-`StampTime` render yields exactly `HH:MM:SS.mmm`
  (12 columns), asserting the date is gone from the TUI form while the headless
  `StampTime::format` bytes are untouched.
- **Day-marker insertion on rollover** — a ring of two lines spanning midnight
  renders a `-- YYYY-MM-DD --` row before the first line *and* one at the boundary;
  and, after evicting the boundary line, the head marker still renders (the
  eviction-ambiguity guard).
- **No service name** — a captured TUI line carries no `[service]` segment (only its
  `[label]` / `[source]` tag), while the headless prefix path still emits
  `[service]`.
- **Unpadded tags** — `[RUN]` / `[OK]` / `[ERR]` / `[fail]` render at natural width
  (no width-5 padding), and the `[fail]` case carries `file:line`.
- **Display-width wrapping with the aligned hang** — a line of mixed narrow /
  EAW-wide glyphs longer than the content width wraps into physical rows each ≤ the
  width by display width, with each continuation aligned-hung at the 13-column indent
  (no marker) and nothing truncated. Includes the degenerate narrow-terminal
  case (no panic, no lost glyph).
- **Physical-row scroll accounting** — with a wrapped line present, `top_line`, the
  `start–end/total` range, and the scrollbar thumb are computed over physical rows
  (a wrapped line counts as its full row span, markers included).

---

## Decision Outcome

- **A time-only, service-less, natural-width TUI log line.** `HH:MM:SS.mmm` (12
  columns, ms kept) · `[label]` (no padding) · message, single-spaced; the per-line
  date, the `[service]` column, and the width-5 tag padding are all dropped on the
  TUI path. *Deciding driver:* reclaim width the per-service view already has.
- **The day marker is synthesized at render, not stored.** `-- YYYY-MM-DD --` at the
  top of the log and at every civil-day rollover, re-emitted at the ring head so
  eviction never re-introduces midnight ambiguity. *Deciding driver:* keep the ring
  format-free and make the eviction edge case vanish.
- **Wrapping by display width replaces truncation.** EAW-wide = 2, zero-width = 0,
  over sanitized text; continuation rows aligned-hang (no marker) at the fixed
  13-column indent; a degenerate width does a no-panic minimum-one-column split.
  *Deciding driver:*
  never lose content.
- **Headless keeps its date and `[service]` label; only the shared tag-unpadding
  reaches it.** *Deciding driver:* the interleaved headless stream earns attribution
  and a full stamp, and the engine seam stays pure with the split at wiring.
- **Scroll math counts physical rows.** Offset, viewport, `top_line`, the range
  label, and the scrollbar thumb all operate in physical-row space; the row count is
  now width-coupled. *Deciding driver:* a wrapped line is several rows and a marker
  is one.

This was a **decision, not an implementation** at authoring: no code, config, or test
landed with this record; the implementation and its tests followed later.

---

## Consequences

- **Width reclaimed, full legibility.** Three redundant columns return to the
  message and long lines wrap instead of vanishing — the two motivating wins land
  together.
- **Headless narration unpads.** Because `narrate::tag` is a single shared source,
  the `[ RUN ]`→`[RUN]` change reaches the headless stream too. This is the one part
  of the format that is not TUI-confined; it is accepted and owned here.
- **Markers survive eviction.** Synthesizing at render (with a head marker before
  the first visible line) means the day is always readable, even after the marker's
  originating line has scrolled out of the ring.
- **Scroll math becomes width-coupled.** Wrapping makes the physical-row count
  depend on terminal width, so a resize changes `total` and the scroll geometry. Not
  a regression — truncation hid this coupling by dropping the overflow — but the
  implementer must respect it.
- **The engine seam stays pure.** `StampTime` and `LogClock` name no OS and no
  vendor; the TUI-vs-headless render policy is chosen entirely by per-surface
  wiring, and the captured ring carries a structured `StampTime` value rather than a
  pre-formatted display string.
- **The pure view grows a wrap/measure responsibility.** The `logview` core now
  measures display width and expands lines into physical rows; it remains a pure
  function of (lines, width) with no TTY type, so it stays fully unit-testable.

---

## Deferred / open questions

- **The concrete display-width function/crate.** The ADR pins the *semantics*
  (EAW-wide = 2, zero-width = 0, over sanitized text) and defers the concrete
  measurement dependency (e.g. a `unicode-width`-style crate) to the implementation.
- **Anything the format does not strictly force.** Colour/style of the marker or the
  continuation hang, list/info-view changes, and per-stream styling are untouched
  (out of scope) and left to later records.

---

## Risks / tradeoffs

- **Marker storage: synthesized vs stored ring entry (chosen: synthesized).**
  Stored-as-a-ring-entry is simpler for the renderer — a marker scrolls and evicts
  like any line — but bakes a display format into the shared capture boundary
  (leaking into headless and the engine) and *re-introduces* midnight ambiguity when
  the marker itself evicts. Synthesizing costs the renderer a per-entry civil date
  and a whole-ring physical-row fold, but keeps the ring format-free, keeps the
  engine pure, and makes the eviction-ambiguity edge case vanish. The stored variant
  is rejected for those reasons; both are stated so the trade is visible.
- **The shared-stamp split.** `StampTime` / `StampingSink` and `narrate::tag` feed
  both surfaces. Chosen resolution: read the clock once (pure `StampTime`), diverge
  the render *policy* at per-surface wiring, and accept that the tag unpadding is a
  genuinely shared change reaching headless. The alternative — a second engine stamp
  string or a headless-only tag path — was rejected as more engine surface for a
  display concern. This ADR describes the split as *situating prose* and does not
  write the wiring.
- **Continuation geometry is inherently approximate.** Because labels are now
  natural width, continuation text hangs under the *label* column (a fixed 13), not
  under each line's variable message column. Accepted: a stable fixed hang is more
  legible and width-independent than chasing each line's label width. The ADR pins
  the fixed-13 hang and says so.
- **Physical-row math couples the viewport to content width.** Wrapping makes the
  row count width-dependent, so a resize changes `total` and the scroll position.
  The ADR names this as a consequence the implementer must handle — it is not a
  regression; truncation only hid it.
