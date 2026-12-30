# ADR-0070 — The `Next` column supersedes the activity sparkline

Status: accepted; **implemented**, 2026-07-15; amended 2026-07-20 (§3: two-unit
countdown) and 2026-09-09 (§6: the list table stretches to the terminal's full
width above a derived floor). The `afkd top` dashboard's **Activity** sparkline
is retired and a **`Next`** column — a per-service countdown to the next
fire/check — takes its place and its flex budget. This **supersedes
[ADR-0036](0036-tui-activity-sparkline-flex-and-resolution.md)** in full (the activity
sampling, the absolute scaling, the glyph-degradation ladder, the width-tracking ring)
and the **Activity-column part of [ADR-0024](0024-interactive-tui-dashboard.md)**.
Like [ADR-0066](0066-service-groups-and-tree-view.md) and
[ADR-0068](0068-run-trace-seam-and-run-tree.md) this is a **design-only** record: it
fixes the shape three sibling changes build against — the uncapped next-fire
computation, the `Next` wire field, and the sparkline rip-out — so each change lands its
piece without re-deciding the whole. No code, config, or test ships with this ADR. It
is **0070** because 0068 (run-trace) and 0069 (no-backcompat) are taken, and 0067 is
the reserved reusable-sessions hole, so 0070 was the next free number. **This was a design-only
record at authoring** — the ADR came first, the implementation later (the `Next`
column ships in the `afkd top` list), so the "design-only" framing above describes the
record, not the feature.

## Why the sparkline goes

The magnitude axis is binary. `SAMPLE_CADENCE` is 1 s and `BUSY_CEILING_MS` is
1000 (`crates/tui/src/sparkline.rs`, one full cadence of busy time), so a service
that runs through a whole sample interval saturates the top glyph and an idle one
reads zero; the seven-level Block ramp and Braille's eight dot-rows resolve a
square wave, and an intermediate value occurs only in the interval a fire starts
and the one it ends. The window is no kinder: the ring is sized to the Activity
column (`ring_capacity_for`, `crates/tui/src/shell.rs`), so at 1 Hz a ~30-cell
column holds about a minute, while afkd services fire on 30 m / 1 h cadences. The
chart is blank almost always; when it is not it says "busy" (the badge already
says that) "for over a minute" (`Elapsed` already says that). The group-row
aggregate was ripped out in `488b8ae` for being lossy — the per-service line is
not lossy, it is *empty*. The column an operator actually wants on a dashboard of
idle scheduled services is **when the next one fires**, and afkd renders that
nowhere.

## §1 — what "next" means, and the column's name

The column is **`Next`**, and its meaning is per trigger family, because "next"
is not one thing:

- **Schedulers** — `interval`, `daily`, `hourly`, `monthly` — show a real
  **next-fire** countdown. `IntervalTrigger` is deadline-based
  (`crates/engine/src/trigger.rs`) and the wall-clock family computes a target it
  walks toward; both have a genuine next firing instant.
- **Pollers** — `trello`, `github_*`, `gitea_*`, `gitlab_*` — show a
  **next-check** countdown. The next poll is known; whether it *fires* depends on
  whether a card/PR is waiting. Calling that "next fire" is a lie the operator
  catches within a minute, so the column carries the honest meaning "it will look
  then" and leans on the `Trigger` cell for the disambiguation it already carries.
  (A leading `~` marker was originally added by §4b to signal "next *check*, not
  promised fire"; it was later dropped as visual noise — see §4b.)
- **Event-driven / manual** — `watch`, `webhook`, `none` — have no next anything;
  their cell is blank (§4).

This is the "Next check" idea, made precise: the pollers are populated,
not blank, because their cadence is the single most common afkd signal.

## §2 — the wire representation: a remaining duration

`Next` crosses the wire as a **remaining duration**, not an absolute instant. The
rationale is load-bearing: `afkd top <ip:port>` attaches a **different host**
([ADR-0060](0060-client-server-split-and-afkd-top.md)), so an absolute instant
imports the daemon's clock skew, while a duration is skew-free. A duration goes
stale between snapshots, so the client **counts down locally** against its own
monotonic clock and **re-anchors** on every snapshot it receives **and on every
live `Event::ServiceNextFire` frame** (see below). Blanking-at-zero (column
flicker) and a `"due"` word (adds width, duplicates nothing useful) are both
rejected.

The snapshot alone is not enough for a **poller**. A poller re-samples a fresh
*short* jittered interval every beat (a few seconds), so its remaining decays
between snapshots and a client seeded only at attach would count its one stamp
down to `0s` and stick there forever, even as the daemon keeps polling. So the
per-service next-fire also crosses **live**: `service_next_fire` broadcasts an
`Event::ServiceNextFire { service, next_ms }` frame each beat (`None` clears),
and the client re-stamps `now + next_ms` on receipt — the between-snapshots twin
of the snapshot seed. This keeps a poller's `<interval>` counting down beat
after beat (and re-arms visibly on a `[t]` force-poll, whose post-poll re-report
rides the same frame), while a **scheduler**'s fixed far-future instant re-anchors
to the same value each beat (a visual no-op). The snapshot remains the durable
seed for a late/reconnecting attach; the live frame is additive (older clients
decode it to `Event::Unknown` and ignore it — no `PROTO_VERSION` bump).

## §3 — format: two-unit (amended 2026-07-20; was coarse, single-unit)

`Next` renders the **two largest units, seconds only under a minute** —
`1h 40m` / `1m 40s` / `40s` — through the very same `layout::format_elapsed`
every other duration on the board already uses. There is no `Next`-specific
formatter: the one it had (`format_next`) is **deleted**, not aliased, so the
tree carries one fewer divergent duration shape rather than one more.

**The superseded decision, kept as the record.** This column originally rendered
**coarse and single-unit** (`4h` / `12m` / `40s`) for two stated reasons, both
overturned here knowingly:

1. **Jitter.** A seconds field changes every tick (`9m 1s → 9m 0s → 8m 59s`)
   where a coarse unit is still and glanceable. Overturned: board-wide
   consistency is worth more than a still countdown — `Liveness` reads
   `1m 40s`, the `▶ Busy` badge `9m 19s`, the run tree's TOOK `26m 55s`, the
   header uptime `3h 10m`, and `Next` was the lone odd one out. The 1 Hz
   heartbeat repaints the row on every tick regardless, so the still field
   bought no repaint the client was not already doing.
2. **Column reflow.** The coarse form is content-narrow, so the cell does not
   reflow as it descends `10m → 9m → 59s`. Moot, not overturned: the column is a
   fixed `Constraint::Length` reserve (`NEXT_COL_WIDTH`) derived from the format,
   not from the content, so it never reflowed for either shape.

The coarse form was also **misleading** at the granularity that matters most:
everything from 60 s to 119 s away read `1m`.

**Width.** The two-unit shape is wider, and the column truncates without an
ellipsis, so the reserve was re-derived: the widest emittable value is
`365d 23h` (8 cells; the tier ceilings below it — `59m 59s`, `23h 59m` — are 7).
That is exactly the 8 the `"Next Run"` header already set as the floor, so
`NEXT_COL_WIDTH` **stays 8**, now exactly saturated rather than carrying dead
reserve, and no cell is taken from the content-fit `Service` column. The
`every_fixed_column_holds_its_widest_cell` pin asserts the saturation, so a future shape that
grows the token by one cell fails there instead of clipping in silence.

## §4 — the no-schedule cells: blank

Stopped, crashed, in-flight, and event-driven services all have no next fire, and
their cell is **empty** — not a `—`. A dash only earns its cell where "no value"
must be distinguished from "value not yet loaded", and the dashboard has no such
ambiguity: a detached client says so in a banner, not by blanking cells. Blank is
already the house style for "nothing here" — group rows leave their string cells
empty, and the group row's Activity cell was left **blank**, not dashed, when the
aggregate sparkline came out in `488b8ae`. A column of dashes down every
watch/webhook/stopped row is a vertical stripe of ink that says nothing; empty
lets the scheduled rows stand out, which is the column's whole point. Prose per
case (`manual`, `on hook`, `on change`) is rejected for that reason plus two
more: it widens the column to its longest word and duplicates the `Trigger` cell
verbatim.

Nothing is lost by blanking, because the row disambiguates the four no-value
cases already: `Trigger` says `watch`/`webhook`/`none` (no schedule exists),
`State` says `Stopped`/`Crashed` (a schedule exists but is not armed), and
`Elapsed` is populated (running — the next fire is unknown until the current one
finishes).

## §4b — pollers: populated, not blanked (the `~` sigil, dropped)

`trello 1m` will *check* in 40 s but may fire nothing; `interval 6h` *will* fire.
Pollers are still **populated, not blanked** — blanking would forfeit the operator
the single most common afkd cadence signal, which is the column's whole reason to
exist.

Originally a poller's `Next` carried a **leading `~`** — `~40s` — to read "next
*check*, not a promised fire". That sigil was **dropped**: in practice it read as
noise in the column. A poller now renders the
**bare** two-unit countdown identical in form to a scheduler's (`40s`), leaning
entirely on the `Trigger` cell (which already names the kind) for the poll/fire
distinction. Since no view reads it, a poller bit is on neither the wire
(`ServiceState`) nor the client card (`CardModel`).

## §5 — the `● Idle` redundancy, answered

`● Idle` plus a countdown looks like it says "armed and waiting" twice. It does
not: `Next` and `Elapsed` are **complementary**, and **at most one** timing cell
is live per row. A service is either **running** (`Elapsed` populated, `Next`
blank) or **parked** (`Next` populated, `Elapsed` blank) — where today one of the
two is always dead. The countdown's value lands precisely on the Idle rows, where
`State` is least informative, so the pairing that looks redundant is in fact the
one that fills the dashboard's blindest cell.

The invariant is "at most one", not "exactly one", because a poller shows **no
`Next`** for the whole poll/claim window: the moment a beat fires — a natural
interval elapse or a `[t]` force-fire — the deadline is **cleared**
(`drive_poll_loop` reports `next_fire(None)`), not merely superseded at the next
beat. A stale countdown ticking against a dead deadline would be a lie, so the
loop clears it at fire rather than leaving it to the next beat (consistent with
§4b's "populated, not blanked" — it is populated whenever there *is* a live
deadline, and blank precisely when there is not).

*Amended.* That window is neither brief nor badge-less. A
claim-bearing beat takes its `queue` lane before it polls, so it can sit there for
the length of a lane-mate's whole run, and the poll and claim that follow are tens
of seconds against a board read a comment at a time. It therefore carries a state
of its own throughout — `▷ Queued` for the lane wait, `◎ Checking` for the vendor
window — each with its dwell in the `Elapsed` cell, so the row is never `Idle`
while it is awake and working. The invariant is untouched: those states populate
`Elapsed`, not `Next`. From there either a claimed unit starts and `Elapsed`
re-anchors on the run (`Busy`), or an empty poll returns to `Idle` and the next
loop head re-arms `Next` fresh.

## §6 — the flex sink moves to `Service`

`Activity` is today the table's **only** `Constraint::Min` column
(`activity_col_width`, `crates/tui/src/shell.rs`); every other column is a fixed
`Length`, and the whole width budget is built on Activity being the single flex
sink. `Next` is narrow and fixed, so the flex must go somewhere, and the obvious
home is **`Service`** — today clamped at `SERVICE_COL_MAX = 24`
(`crates/tui/src/shell.rs`), which truncates long service names on a wide
terminal. Reassigning the flex to `Service` is a deliberate, **visible
improvement**: long names stop truncating when the terminal has room to show
them. It is recorded here so the sibling change lands it as the design, not as a
side effect of removing Activity.

### Amendment (2026-09-09) — above the stretch floor, the remainder is spent

§6 as written moved the flex sink to `Service`. The tree then went one step
further: `Service` became **content-fit** — sized to the widest name over the
fully-expanded row set — so the fixed columns hug the names, and the width
neither the names nor the reserves used **parked as dead space on the right
edge** under the table's `Flex::Start`. That fixed the sink's real defect (a
short-named board shoving `State` to the far right and leaving a lake of blank
between the two) but bought the operator nothing for a wide terminal: at 200
columns the table used exactly the span it used at 100.

This amendment consumes that remainder again, **above a derived floor only**:

- **The floor** is the ladder's top rung — `column_reserve(COLUMN_ORDER)` plus
  the `SERVICE_COL_WANT` name budget, 90 today (`shell::stretch_floor`). It is
  computed, never written down, so widening any column moves it with the column.
  Every rung of the narrow shed is strictly below it, so **no shed frame changes
  at all**: below the floor the layout is bit-for-bit what it was, `Service`
  included. The 15-odd spare cells inside a shed rung stay parked deliberately —
  spending them would move the ladder's own reflow.
- **The split** is `Trigger` a quarter of the slack, capped at double its named
  reserve (`TRIGGER_SLACK_SHARE`, `TRIGGER_STRETCH_MAX`), and `Service` the whole
  remainder after it. `Service` is derived *as* the leftover, so the columns and
  their gutters sum to the terminal width exactly rather than by a rounding
  argument. `State`, `Last Activity` and `Next Run` are format-saturated — their
  widest emittable value equals their header — so a cell added to them is dead,
  and they keep their named reserve at every width. `COLUMN_SPACING` is shared
  with the `Queues` section ([ADR-0025](0025-tui-list-view.md)), so the
  gutter is not where the slack goes either.
- **The deliberate consequence.** Above the floor `Service` is a pure function of
  the terminal width, so no column moves as a service is added, renamed,
  filtered or collapsed — the wobble the content-fit design was chosen to avoid,
  now avoided by construction rather than by measuring the fully-expanded set.
  The content-fit fold (`layout::list_view` → `service_content_width`) therefore
  governs the **shed rungs alone**. Its one cost is bounded by the `Trigger` cap:
  a name wider than the stretched column renders whole at most 16 terminal
  columns later than a content-fit column would have shown it, and never worse
  than that at any width.
- **The `Trigger` cell's eliding budget is the stretched width**, not the bare
  reserve, so a config-sourced duration that elides at the floor renders whole
  once the column has grown past it.

The `Queues` section below the list is **not** in this amendment: it is its own
table on its own ladder, and ADR-0025's decoupling — a lane name must not widen
`Service`, a service name must not move a cell in the section — is exactly what
separate ladders keep.

## §7 — the rip-out this ADR sanctions

The removal is not confined to the TUI, and each piece below is sanctioned so a
sibling change has the licence to delete it:

- **The `sparkline_style block|braille|ascii` top-level DSL directive**
  (`crates/config/src/grammar.rs`; `SparklineStyleSetting`,
  `crates/config/src/model.rs`). This is a **DSL removal** under
  [ADR-0069](0069-no-backward-compat-before-1.0.md): it is **not aliased and not
  warned**. A config that still names `sparkline_style` **fails to load**
  with a message telling the operator to delete the line — the blast radius is
  a user's own config plus the repo fixtures, edited in the same commit.
- **The `busy_ms` wire field** (`crates/app/src/proto.rs`). Removed, and
  **`PROTO_VERSION` does not move**. `busy_ms` is `#[serde(default)]` and serde
  ignores unknown fields, so the removal is symmetric-safe in both directions: an
  old peer defaults the now-missing field to `0`, and a new peer ignores an old
  daemon's stray field. That is the same forward/back-compatible class as
  [ADR-0060](0060-client-server-split-and-afkd-top.md) §3's additive
  `group`/`busy_ms` precedents, so §3's no-bump conclusion carries to the
  removal.
- **The `service_busy` and `service_busy_started` Reporter methods**
  (`crates/engine/src/report.rs`), their paired wire `Event` variants
  (`crates/app/src/proto.rs`), the `BroadcastReporter` forwarding
  (`crates/app/src/host.rs`), and the supervisor emit site
  (`crates/engine/src/supervisor.rs`) — the activity ring is their sole consumer,
  so they go with it.
- **`crates/tui/src/sparkline.rs` and `crates/tui/src/history.rs`, deleted
  whole.** **`crates/tui/src/ring.rs` stays** — `LogRing` uses it
  (`crates/tui/src/logring.rs`). The sampling machinery in
  `crates/tui/src/shell.rs` (`SAMPLE_CADENCE`, `BUSY_CEILING_MS`,
  `sample_activity`, `ring_capacity_for`, `activity_col_width`) is sanctioned for
  removal by the sibling changes.

## The obstacle the sibling changes inherit

**Nothing in afkd computes a next-fire instant today.** `NextFire.gap` is capped
at `MAX_WAIT = 60 s` **by design** (`crates/engine/src/schedule.rs`): the
wall-clock triggers do not compute "4h31m", they compute "wait ≤ 60 s and look
again", so the `drive` loop wakes each minute, re-reads `civil_now`, and
recomputes the remaining gap — which is exactly what keeps drift and
suspend/resume from accumulating. The `Next` countdown therefore needs an
**uncapped** next-fire computation **alongside** the capped wait, not instead of
it: the cap stays for the drive loop, and a new uncapped read (in `schedule.rs` /
`trigger.rs`) feeds the wire field. This ADR names that as the seam and leaves the
plumbing to that change.

## Non-goals

The implementation of any of the above — the uncapped next-fire computation, the
`Next` wire field and its client-side re-anchoring countdown, the removals, and
the `Service`-flex re-layout are each a sibling change. Naming the exact reused
formatter fn, the precise `Length` for the `Next` column, and the wire frame
bytes are those changes' to fix, not this ADR's. They are listed here only so a
sibling change does not read them into this record's scope.
