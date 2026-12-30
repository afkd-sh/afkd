# ADR-0025 — TUI list view: a single full-height table on `ratatui`

Status: accepted. 2026-06-25. Replaces the card-grid dashboard of
[ADR-0024](0024-interactive-tui-dashboard.md) ("Mockup C") with a **single
full-height list/table** view, used regardless of service count, rendered with the
**`ratatui`** crate on the existing `crossterm` backend (additive — `crossterm`
stays). **Supersedes the UI portion of [ADR-0024](0024-interactive-tui-dashboard.md)**;
that ADR's observer seam remains in force untouched.

**Builds on** [ADR-0024](0024-interactive-tui-dashboard.md) (the `afkd-tui` crate,
the pure view-model core, the `ChannelReporter` → `ServiceEvent` → fold loop, and
`run -i`). Pairs with [ADR-0026](0026-service-control-seam.md) (the start/stop seam
the `s`/`S` keys drive) and [ADR-0027](0027-log-capture-seam.md) (the `l` log view).

## Context

ADR-0024 shipped a card-grid layout (`afkd_tui::layout`, hand-rolled string math)
plus a manual draw in `shell`. A grid reads well for two or three services and
degrades fast: cards reflow on resize, column alignment is by hand, and there is no
natural place to scroll once the services outnumber the rows that fit. A long-running
host with a dozen services wants the *systemctl* feel — one stable column layout, one
row per service, scannable top to bottom — not a wall of cards.

Hand-rolled grid math also makes every alignment a manual chore. We were already
re-deriving what a table widget gives for free (fixed header, flexing body, a
scrollbar). The cost of adopting a render crate is now lower than the cost of
maintaining the string layout.

## Decision

### One table, always

A **single full-height list/table** is the view at every service count. The card grid
(`layout.rs`'s grid path and the manual draw in `shell.rs`) is removed. Columns:

```
#  ·  state  ·  service  ·  trigger·cadence  ·  "runs ✗fails"  ·  history sparkline  ·  when
```

`when` is **elapsed** for a busy service (time in the current fire) and **next-fire**
for an idle one — the front-end owns the clock (the seam is clock-free, ADR-0024).

### `ratatui` on the `crossterm` backend (additive)

Adopt `ratatui` as the renderer, on the **existing** `crossterm` backend — `crossterm`
stays for raw-mode/keys/alternate-screen, so the RAII terminal guard of ADR-0024 is
unchanged. `ratatui` replaces only the hand-rolled string layout (`layout.rs`) and the
manual draw loop (`shell.rs`). The **pure modules survive verbatim**:

- `model` — the view-model fold (`DashboardModel::apply`), still the deterministic
  data core; `ratatui` reads it, never owns it.
- `sparkline` — the **string** sparkline (`▁▂▃▄▅▆▇`), kept **explicitly over**
  `ratatui`'s block `Sparkline` widget: we need an **inline table-cell string**, not a
  widget that owns its own rect. Composing a widget per cell would fight the table
  layout; a string drops straight into a `Cell`.
- `history` (`FireRing`) and `event` — unchanged.

So the boundary of ADR-0024 holds: the pure core is still terminal-free and unit-tested
without a TTY; only the effectful shell learns about `ratatui`.

### Status vocabulary (the `Badge` rename)

The badge vocabulary becomes:

- **idle** — armed, waiting on its trigger.
- **busy** — firing (renamed from ADR-0024's `Run`).
- **ERR** — last fire failed.
- **stop** — stopped at runtime (new; see [ADR-0026](0026-service-control-seam.md)).
- **exiting** — draining toward quit (new; see [ADR-0026](0026-service-control-seam.md)).
- **down** — `init`-faulted, never armed (dimmed; the ADR-0024 §2c rule that an
  init-faulted service stays `down`, never `ERR`).

`stop` supersedes the dormant `Paused` variant's display role; `exiting` is the
shutdown-state render. The reserved `service_paused` event (`report.rs:33`) is what
flips a service to `stop` once ADR-0026 wires the control seam.

### Layout rule (flex + pin)

The table region **flexes to fill** the terminal:

```
table height = H − (header + column row + rule + separator + footer + bottom border)
```

- **Fewer services than fit** → blank filler rows pad the body so the **bottom border
  pins to the terminal's last line** (no floating box mid-screen).
- **More services than fit** → the body **scrolls** with a scrollbar; header and footer
  stay **pinned**.

In `ratatui` this is a `Constraint::Min(0)` table sandwiched between fixed header and
footer chunks; the scrollbar rides the body chunk.

### Key handling — one source of truth

List mode has exactly one key table (no scattered handlers):

| Key        | Action                              |
|------------|-------------------------------------|
| `↑`/`↓`, `j`/`k` | move selection                |
| `1`–`9`    | jump to row N                       |
| `/`        | filter (substring on service name)  |
| `s`        | start the selected service          |
| `S`        | stop the selected service           |
| `l`        | open the selected service's log     |
| `q` → `Q`  | quit (graceful) → force-quit        |

`s`/`S`/`l` are defined by [ADR-0026](0026-service-control-seam.md) (start/stop) and
[ADR-0027](0027-log-capture-seam.md) (log). `q`/`Q` map onto the existing
`Graceful`/`Forced` shutdown machine (see ADR-0026).

**Reload (`r`) is removed entirely.** ADR-0024's validate-then-drain-and-restart key
is out of scope here; the list view ships without it.

### Target frame

The full-height list, width-aligned to 74 columns:

```
┌─ afkd ──────────────────────── ● running · 5 services · up 3d 04:12 ─┐
│  #   state  service        trigger         runs     history  when      │
│ ────────────────────────────────────────────────────────────────────── │
│ ▸ 1  ▸ busy deploy_stage   none            142 ✗4   ▁▂▃▅▇▆▅▃ 02:14     │
│   2  ● idle nightly_docs   interval·1h     73 ✗0    ▁▁▂▁▂▃▂▁ 41m       │
│   3  ● idle standup_prep   daily·09:00     18 ✗0    ▁▁▁▁▁▁▁▁ 16h       │
│   4  ● idle poll_inbox     hourly·:15      210 ✗3   ▂▁▂▃▂▁▂▄ 9m        │
│   5  ✗ ERR  rebuild_docs   watch·docs/     55 ✗3    ▃▂▁▂▇▃▂▁ 2m        │
├────────────────────────────────────────────────────────────────────────┤
│ ▸ 1 deploy_stage · busy   [S] stop  [l] log  / find  q quit            │
└────────────────────────────────────────────────────────────────────────┘
```

### Glyph-width discipline (alignment is load-bearing)

Cells use **only single-width glyphs**. The status dots and block characters used here
— `●` `▸` `✗` `◓` `◒` and the sparkline blocks `▁▂▃▄▅▆▇` — are East Asian Width
*Narrow* and carry no emoji-presentation variation, so they render width-1 and the
columns line up. (One honest caveat: `●` (U+25CF) is the conventional idle dot but is
EAW *Ambiguous* — a CJK-wide terminal may render it double-width; the guarantee is
best-effort, holding on non-CJK / ambiguous=narrow terminals. The other glyphs are
unambiguously Narrow.) **Emoji-presentation glyphs (e.g. `⚠`/`⏱`) are banned from
cells**: many render double-width, which silently shifts every column to their right
and breaks the alignment the table depends on. The earlier `▶`/`◐` (U+25B6/U+25D0) were
EAW *Ambiguous* + emoji-presentation and are replaced by `▸`/`◓`/`◒` (slice 5). New
glyphs must be checked for width-1 before they enter a cell.

## Consequences

- The grid path and the manual draw leave the codebase; `ratatui` owns layout and the
  scrollbar, removing the hand-rolled alignment math.
- A new dependency (`ratatui`) enters `afkd-tui` only; the one-way DAG is unchanged
  (engine/system/config/sandbox still do not see the tui crate).
- The pure core (`model`/`sparkline`/`history`/`event`) is untouched, so its unit tests
  and the ADR-0024 fold contract carry over.
- `r` (reload) is gone; restoring it is a separate future decision, not a regression to
  re-open here.

## Amendment (2026-09-04) — the list filters on two axes: the needle and the busy lens

The `/` filter above is now **one of two** independent axes, and they **intersect**:

- **The needle (`/`) matches names** — case-insensitive substring over a service's name
  *or* its group's ([ADR-0064](0064-group-scoped-operator-keys.md)). Unchanged.
- **The busy lens (`b`) matches state.** With it on, the board keeps a card iff a command
  **of the service's own** is in flight — `Starting` (its `init`), `Busy` (its fire),
  `Stopping` (its `cleanup`/drain) — and so does **`Crashed`**: it is the board's alarm
  state, and a lens that can hide an alarm is a trap. `Idle` and `Stopped` drop out, and so
  do the two deliberate exclusions, **`Queued` and `Checking`**: a queued beat is parked at
  its `queue NAME` lane's door and promises a turn, not a fire (it may take the lane, look
  at its board, find nothing and go back to `Idle`), and a checking one is asking its
  *vendor* for work, which is not the service's own — neither burns a fire clock, and a
  board of forge pollers spends most of its wall time in them, so a lens that kept them
  separated nothing. The accepted consequence is that a poller **pops in and out** of the
  lensed board: absent while it queues and checks, there the moment it claims work, gone
  again when the fire settles `Idle`. That is the intent. The predicate is
  `Badge::is_working`, deliberately **not** `!Badge::is_alive` — that split answers "does
  this count toward the header's `up N`", and as the lens's keep-predicate it parts from
  this one both ways round on **four** variants: it would keep every `Idle`, `Queued` and
  `Checking`, the very rows the lens exists to get out of the way, *and* hide the `Crashed`
  alarm. One sentence, no per-badge decoder ring: *keep only what is running something,
  plus the alarm*.

A card must satisfy **both** to survive. `Esc` clears the needle and leaves the lens; `b`
toggles the lens and leaves the needle; while the filter prompt is open `b` types a `b`,
because the typing surface owns the keyboard before any overview binding is looked up.

Both axes filter at the single `visible_cards` funnel, so the lens reaches every consumer of
it with no second code path — the row sequence, a group header's rollup and its operator
fan-out, the `1..N` renumbering — and a lensed group header rolls up only its surviving
members, exactly as a needled one already does. **Except the `expanded_rows` column
measurement**, which reads the needle axis alone (`needle_cards`): the content-fit `Service`
column is sized for *stability*, the same argument that already makes it collapse-independent,
and the lensed set churns on its own — a service joins the board the moment it goes busy and
drops off when it finishes — so measuring it would reflow every column right of `Service`
both on the keypress and under an operator who never touched a key. The measured set is then a
superset of the rendered one, so the column can only be wider than the lensed board needs. `L`
(expand every group) sources its paths from that same measurement, so it too follows the
needle rather than the lens: under the lens it expands the all-quiet groups as well, leaving a
tree that is fully open when the lens comes off. Like a
non-empty needle, the lens **force-expands** the groups that survive it (a folded header
must not hide the busy member the key was pressed to find) and emits no header for a group
with no survivor — display-only, never mutating the collapse set, so clearing the lens
restores the fold.

The lens is a **session gesture**, not a config setting: there is no way to boot with it
on. It rides `ViewState` to the daemon beside the folds and the flat/grouped choice
([ADR-0066](0066-service-groups-and-tree-view.md)'s 2026-07-22 amendment), so a client that
lenses the board, loses the daemon and re-attaches comes back lensed; the wire field is
`skip_serializing_if`-elided when off, so an unlensed client's frame is byte-identical to
one from a peer that never knew the field. The footer carries the state in the key cell
itself — `b busy ○` off, `b busy ●` on — in the service-row, group-header **and**
no-selection arms, the last of these load-bearing: a board lensed to zero rows lands there,
and that cell is the only thing naming the key that undoes it.

Deliberately **not** part of this: no sorting (the list stays in config order), no cursor
pinning (a service that goes quiet under the lens reads as *gone* to `resolve_selection`
and the cursor falls to the nearest survivor, exactly as under a needle), no effect on the
run/info views (they resolve their service across **all** cards), and no header counter —
the footer's `● / ○` is the only new state readout.

**The key table below is superseded** and not edited (it still names the retired `S`, `l`
and `1`–`9`); the live tables are `docs/cli.md`'s `afkd top` key list and
`docs/configuration.md`'s keymap inventory.

## Amendment (2026-09-06) — the board lists its queue lanes, and `h`/`l` move the one at the cursor

`afkd top` grows a **queue** section: a blank separator row, a non-selectable column-header
row below the last service/group row, then one selectable row per distinct lane the board
knows about. The section is drawn **only** when at least one card names a lane, so a lane-less
config sees byte-for-byte the board it saw before.

The **separator** is a genuine row in the flattened sequence (`VisibleRow::Spacer`), not a
render-time gap: it costs one body row on a short terminal, and that is what buys the section
its edge — without it the header row butts against the last service and reads as one more tree
row. It is emitted only when a service/group row precedes it, so a board whose whole tree is
hidden behind a `/` needle (the section ignores the needle) opens on the header rather than on
a blank line. Being one row *and* one screen line, it leaves both grid-escaping overpaint
passes' `1 + (d - offset)` arithmetic untouched.

Three new row kinds carry it, in the same flatten every other row goes through
(`build_rows`, at **both** its return points) — so "row *n* is row *n*" still lives in one
place and the cursor still holds an identity (`RowKey::Queue`, the lane's canonical name). The
section does **not** ride the list's grid, though: it measures and lays out itself, and the
content-fit `Service` column counts it as zero (see below). The lane fold reads
`self.cards`, **not** the filtered set: the `/` needle and the busy lens leave the section
alone, deliberately breaking the list's usual "one funnel filters everything" symmetry,
because hiding `ops::gpu` when no *service* name matched would hide the very lever the
operator went looking for.

The section is its **own small table**, not a set of cells in the list's grid — because a lane
is not a service. Sizing a lane's identity against the `Service` column let one long lane name
widen every service row's cell, and pinning the lane's numbers to the `State` column's x spent
the last of that column's budget on a row that had no business there. So the section carries
five columns of its own (`layout::QUEUE_COLUMN_ORDER`, the section's `COLUMN_ORDER`), laid from
column **0** with the list's own `COLUMN_SPACING` between them:

```text
Queue         Slots              Parallelism   Held   Waiting
🧵 ops::gpu   ▮▮▯ ╎ ∙            3             2      1
🧵 ops::io    ▮ ╎ ∙∙∙∙∙∙∙∙∙      1             1      9
🧵 bulk       ▯▯▯▯ +28           32            0      0
```

**Glyphs superseded** by the 2026-11-16 diamonds amendment below: a held run drawn `▮` in this
sample and in the `Slots` paragraph below is now `◆`, and a waiting one drawn `∙` is now `◇`;
the rules stand as written.

**Names, lead and cost superseded** by the 2026-11-16 names amendment below: the columns this
section heads `Slots` and `Parallelism` are `Usage` and `Capacity`, `Capacity` is 8 cells where
`Parallelism` was 11, a lane leads with the one-cell `≡` where this sample draws 🧵, and the
section costs 47 cells past its name column, not 50; the rules stand as written.

`Queue` is content-fit **over the section's own lanes alone** — floor 6, capped at what the
other four leave — so no lane name reaches the `Service` column and no service name reaches
here. The other four are constants (16, 11, 4, 7). Every column flushes left, so each cell
starts under its header's first letter, and each count is right-aligned inside its own fixed
two-cell field at its column's left edge, so the counts still stack down the section. `h`/`l`
on one lane therefore move nothing on another: a widened lane redraws its own bar and its own
number, in its own columns.

Both the header line and every lane line escape the grid **whole** — a ratatui `Table` cell
clips to its column — taking the **same escape the activity peek takes**, a second
grid-escaping overpaint (`render_queue_rows` beside `render_peek_rails`) painted across the
list's full content width and carrying the row's neutral selection style, so the bar runs under
a selected lane unbroken. Neither line spends `top_level_lead`: the section aligns with nothing
above it, so a view-keyed lead would only make it wobble between the flat and the grouped view.
The header row wears `Modifier::BOLD`, the same weight the list's own column-header row takes.

The bar pictures **capacity** only, so the section draws the line *outside* the lane's door
too: under `Slots`, past the `╎` fence, one `∙` pip per lane-mate badged `Queued`. Two
lanes reading `▮▮▮` look identical at a glance whether one has nothing queued and the other
nine fires stacked behind it, which is exactly the moment the operator reaches for `l`. Both
runs are **fitted to the field** (the 2026-09-11 amendment below): one cell per slot and one
dot per waiter for as many as the column holds, and a run that does not fit whole ends in a
` +N` naming exactly how many it could not draw. The pips ride directly behind the bar's own
door, not at a fixed sub-column: a one-slot lane's first pip sits at the field's fourth cell,
an eight-slot lane's at its eleventh. That is the one place a cell's content position depends
on the row's own numbers, and it is contained inside the field's 16-cell floor, so no other
column and no other row moves — padding the bar out to eight first would reopen the gap the
adjacency closes.

**Unknown width superseded** by the 2026-11-16 capacity amendment below: every lane's capacity
is known, so the "unknown width" in the paragraph below and its `?` under `Parallelism` describe
no lane; the zero-width rules stand as written, as the later amendments amend them.

At a width of **zero** and at an unknown width the bar paints **blank** rather than being
dropped — there are no slots to picture, and losing the column with the bar would slide that
lane's numbers left of its neighbours'. Such a lane draws no fence and no pips either, however
many wait on it — pips alone under a
`Slots` header would read as slots outright — and keeps that field blank for the same reason;
the `Waiting` count still says how many wait. An unknown width (the daemon has sent none for
any member) reads `?` under `Parallelism` on the same grounds: a blank column mid-row reads as
a paint fault. A count wider than its own column's label widens its **own** row's tail and no
other row moves; folding the section's widest count back in would reintroduce the very float
this removes. Under `Waiting` that only bites past six digits, and it is the last column, so
nothing stands right of it anyway.

**Cost superseded** by the 2026-11-16 names amendment below: past its name column the section
costs **47** cells (`3+16+3+8+3+4+3+7`), so a lane named `ops.gpu` needs `9 + 47 = 56` columns;
the trade below stands as written.

Past its name column the section costs a constant **50** cells (`3+16+3+11+3+4+3+7`), so a lane
named `ops::gpu` needs `11 + 50 = 61` columns for its row to paint whole. That floor is the
section's own, derived from its own columns — nothing about it is borrowed from the list's shed
ladder or its `SERVICE_COL_WANT` reserve. Below it the **name** column gives up cells and the
lane name elides with `…` through the same helper the overpaint already calls, while all four
number cells still paint: that is the accepted trade, and it is the right one, because a
number that is sometimes missing is worse than a name that is sometimes short.

Against the glyph-width discipline above: `▮` (U+25AE), `▯` (U+25AF), `∙` (U+2219) and the
fence `╎` (U+254E) are all EAW **Narrow/Neutral** with no emoji presentation and no VS16 —
strictly better than the `●` this ADR already caveats — and a colocated test measures all of
them at one cell rather than trusting the table. `∙` is the deliberate pick among the small
marks: its round neighbours `•` (U+2022) and `●` (U+25CF) are EAW *Ambiguous* and would take
two cells in a CJK-wide terminal, smearing the field they sit in — which a pip run forty long
makes a worse fault than it was at four — and `●` is already the `Idle` badge glyph. The fence
takes `╎` over the solid `│` (U+2502) on the same grounds, and it is in the same box-drawing
family as the tree guides the list already paints. **Superseded for the held and waiting
glyphs** by the 2026-11-16 diamonds amendment below: they are now the East Asian *Ambiguous*
`◆` and `◇`, so the Narrow/Neutral claim and the `∙` pick no longer hold for them; `▯` and the
fence `╎` stand as written. The lane's lead glyph plus **one** space is the `Queue` column's own
three-cell lead, so the lane names stack under the `Queue` label whatever the section's fold
makes that column (the 2026-09-10 amendment below makes that lead an emoji, and says why the
discipline does not forbid it). **Superseded** by the 2026-11-16 names amendment below: the
lead is the one-cell `≡`, so with its space it is two cells, not three.
`held` is the places the daemon's slot counts held on the lane — a member's run, a
claim-bearing poll while it asks its board, or a `with queue(…)` block — and `waiting` the
takers parked at its door; both are the **daemon's** counts, read off its lane table, and the
section lists every lane the daemon declares (the 2026-10-28 amendment below, which supersedes
the board census this paragraph first defined).

The keys are a new **`queues` keymap scope** bound to `h left` / `l right`, not two more
`overview` actions: those chords are already `group_collapse`/`group_expand` there, and two
actions on one key in one context is a hard `ConfigError::KeyCollision`. Collision and steal
are both per-`Ctx`, so a fresh `Ctx::Queues` costs nothing at load-validate time; dispatch
consults `queues` **after** `global` and **before** `overview` while the cursor sits on a
lane row, so it *shadows* the group fold rather than colliding with it and every other
overview key keeps working there. Both verbs resolve to the **existing**
`Control::QueueNarrow`/`QueueWiden`, so the drain gate, the app's dispatch arm and the
`Meta::QueueParallelism` flash are reused unchanged — the app's only change is a fallback:
the lane and the base width come from whichever of `selected_card()`/`selected_queue()`
resolves. Everything else on a lane row is inert: `selected_targets` is empty (so no
operator key and no fan-out confirm modal), no group resolves, and the footer arm carries no
inspect category.

## Amendment (2026-09-09) — the waiting pips move into the `Slots` field

**Names superseded** by the 2026-11-16 names amendment below: the field headed `Slots` here is
`Usage`, and `Parallelism` is `Capacity`.

**Unknown width superseded** by the 2026-11-16 capacity amendment below: no lane is "of unknown
width"; the rest stands as written.

The pips no longer hang off the `Waiting` count: they ride **directly behind the bar**, one
space after it, inside the `Slots` field — which widens to `8 + 1 + 5` = **14** while `Waiting`
narrows to its own label's **7**, taking the section's fixed cost past the name column from 43
to **48**. This reverses the 2026-09-06 decision above, whose reason was that `▪` is
deliberately not a slot and a `Slots` header over the pips would say it is.

Adjacency wins instead. A lane is **one** picture — this wide, this much held, this many
stacked outside the door — and splitting it across eleven cells of `Parallelism` and four of
`Held` made the operator read the far right of the row and then jump back left. The distinct
glyph and the space gap carry the not-a-slot distinction the header no longer does, and the
exact number under `Waiting` is what the operator reads the moment the pips say `+`. The
bar-less rule matters more inside the merged field, not less: pips alone under a `Slots`
header would read as slots outright, so a lane above eight slots or of unknown width still
draws neither.

## Amendment (2026-09-10) — the section stretches to the terminal's full width

The `Queue` column stops being content-fit. It is now the section's **slack sink**: everything
the four fixed columns and their four gutters leave of the list's content width, floored at 6
(`layout::queue_name_col`). The five columns and four gutters therefore sum to that width
exactly and the section's last column ends on the terminal's right edge, where the 2026-09-06
decision above stopped the table wherever the longest lane name happened to end and parked the
rest of every row as dead space. **This supersedes that decision's "`Queue` is content-fit over
the section's own lanes alone"**; the floor, the four constant widths, the two-cell number
fields and the `…` elision below `name + 48` all stand exactly as written.

The four answers that shaped the list's own stretch ([ADR-0070](0070-next-column-supersedes-activity-sparkline.md) §6,
amended 2026-09-09) apply here verbatim:

- **The slack is a pure function of the terminal width**, never of content, so no column floats
  as lanes come and go.
- **It is weighted toward the column that runs out of room** — here the lane name, which is
  also the only elastic one, so it takes the whole remainder.
- **The two tables stay on separate ladders.** The decoupling this section was built for
  survives and gets *stronger*: the name column is folded over neither table's content, so a
  lane name sizes nothing at all and a service name reaches nothing here. The section and the
  list share only `COLUMN_SPACING`.
- **Every floor stays where it is**, so the stretch is purely additive: the new width is never
  smaller than the content fit's, and is *equal* to it at every width below the section's own
  content floor — the narrow end of the section is byte-identical, elisions included.

The consequence to accept is the mirror of the list's: at 400 columns a `builds` lane sits some
340 cells left of its bar. The `Service` column above behaves identically, so the two tables at
least agree in character — and the alternative, floating the column on content, is the reflow
this section was created to remove.

Recorded in `docs/tui-style.md` §6, which also names the enforcing tests.

## Amendment (2026-09-10) — the `Slots` field is hued from the badge roles

**Glyphs superseded** by the 2026-11-16 diamonds amendment below: a held run drawn `▮` here is
now `◆` and a waiting one drawn `∙` (or `▪`) is now `◇`; the rules stand as written. Its `Slots`
field is headed `Usage`, and `layout::SlotRanges` is `layout::UsageRanges` (the 2026-11-16 names
amendment below).

**Unknown width superseded** by the 2026-11-16 capacity amendment below: the bullet "**A
bar-less lane is untouched**" names an unknown width (`?`), which no lane has; the rules stand as
written.

The three runs inside a lane's `Slots` field stop painting in the screen's ordinary ink and
take the roles they already mean two rows above: a held `▮` is `badge_style(Badge::Busy, …)`
— the accent, bold — a waiting `▪` (its `+` overflow cap included) is
`badge_style(Badge::Queued, …)` — the pre-fire step, dim — and a free `▯` is
`recede_style(true, …)`, the muted recede. The section was the one live surface on the board
stating a running/waiting fact without the palette everything else states it with, while
folding those facts off the very cards the badges above describe.

The styles are **asked for**, never re-spelled: `shell::queue_lane_spans` calls the same two
helpers the badges and the receded cells call, so re-hueing a badge moves the bar with it and
no `Color` literal enters production outside `tui::palette` — the single-sourcing
`header_accent_style` already does for the header's quit dot.

Decisions, not accidents:

- **A held cell is undifferentiated.** `held` counts the lane-mates badged `Busy` **or**
  `Checking` **or** still draining a run (above, and the 2026-10-08 amendment), and the bar is
  a **count, not a census** — there is no ordering that
  says which member holds cell 2 — so every held cell wears the accent and a lane holding one
  `Busy` and one `Checking` member paints `▮▮`, both accent. Hueing cell *i* by the badge of
  member *i* is explicitly refused.
- **Nothing else on the line moves.** Same glyphs, same widths, same text, same columns: the
  lane's lead glyph, the lane name, the one-space gap between bar and pips and all four
  numbers keep exactly the weight and ink they have today. The composed line is byte-for-byte what it was, so every
  assertion that reads the section as plain text passes untouched.
- **The space gap still carries the distinction.** The hue is a second cue on the axis the
  2026-09-09 amendment above opened, not a replacement for it.
- **`NO_COLOR` gains no new posture.** Under `Palette::Plain` held keeps its `BOLD`, the pips
  their `DIM`, and the free cell takes `recede_style`'s ungated muted leg — the same fg the
  `::` on that very line already paints there.
- **A bar-less lane is untouched.** Above the eight-cell cap, at an unknown width (`?`) and at
  a paused `parallelism 0` the field is blank and draws no pips either, so all three runs are
  empty and the row paints byte-identically to before.

The shell never scans the rendered line for `▮`/`▯`/`▪` — a lane name is user-supplied and
could spell one. `layout::queue_lane_line` composes the three byte ranges (`layout::SlotRanges`)
the way it already composes the name range, and the lane row carries them on
`RowKind::Queue`; `queue_lane_spans` emits a byte **partition** of the line from them, so
`elide_spans` still clips span-wise and every surviving span keeps its style.

Enforced by `shell::a_painted_lane_row_hues_its_held_free_and_waiting_runs` (three runs, three
pairwise-distinct looks, in all four palettes, over a `::`-qualified **and** a separator-less
lane, on and off the selection bar, and no hue at all on a bar-less lane),
`layout::a_lane_lines_slot_ranges_address_its_glyph_runs` and the depth differential
`shell::the_two_coloured_arms_differ_only_in_hue`, which gained the section as a fourth case.
Recorded in `docs/tui-style.md` §5.

## Amendment (2026-09-10) — the lane lead is an emoji, one space, like every row above it

**Superseded** by the 2026-11-16 names amendment below, but for its rule that every identity
cell is a glyph, one space and a name: a lane leads with the one-cell `≡`, not 🧵, and a
default-icon service row with the one-cell `◇`/`◆`/`▫`, not a two-cell diamond;
`QUEUE_LANE_PREFIX_W` is `layout::queue_prefix_w`, two cells, and the name's byte range is
composed. The traffic-light refusal stands, recorded in `docs/tui-style.md` §5 rather than on
the const.

Every identity cell this view draws is an **icon, one space, a name**: a service row leads with
a two-cell diamond (🔹/🔸/🔷/🔶, or the switched-off ▪️) and a group header with 📦/📜. The
`Queues` section was the one row kind that did not — it led with `⇶` (U+21F6) and **two**
spaces to reach the same three-cell lead — so the one rule the surface otherwise obeys had a
single exception in it, and a thin monochrome arrow sat directly under a stack of emoji icons
reading as another program's output. The lead becomes **🧵** (U+1F9F5, spool of thread: a lane
with a parallelism is a thread pool, fed through at a controlled rate) plus **one** space.

**Why the glyph-width discipline above does not forbid it.** That ban is on width the layout
has **not budgeted** — a stray `⚠` dropped inside a `Table` cell, which silently shifts every
column right of it. This lead is the opposite: a budgeted constant
(`layout::QUEUE_LANE_PREFIX_W`) that the section composes and pads by *display width*
(`layout::queue_compose`), and it is the same budgeting that already lets a 2-cell 🔹 sit in
the `Service` cell of every row above. Two measured identities make the swap a swap and not a
re-layout, both against the workspace's pinned `unicode-width`: `"🧵 "` is **3 cells**, exactly
what `"⇶  "` was, so `QUEUE_LANE_PREFIX_W` stays `3` and no lane's four number cells move; and
it is **5 bytes**, exactly what `"⇶  "` was, so `queue_lane_line`'s composed `name_range` and
the shell's separator split land on the same offsets. 🧵 has `Emoji_Presentation=Yes` and
carries no VS16, so it stays a single Rust `char` and needs nothing from
`shell::pin_wide_glyph_widths`, which only claims the trailing column of a VS16 sequence.

**No traffic light.** 🚦/🚥 is the apter queue metaphor and is refused: `docs/tui-style.md` §5
reserves colour for one meaning and red for *broken*, so a permanently red-bearing glyph on
every healthy lane row would read as a standing alarm. The reasoning lives on the const itself
(`layout::QUEUE_LANE_GLYPH`), where the next "nicer" pick would be made.

`layout::the_section_glyphs_measure_the_cells_their_columns_budget` splits what was one
width-1 loop: the three **slot** glyphs keep it (a bar's length must be its slot count), and
`layout::the_marks_measure_one_cell` measures the lane lead, then at **two** cells, one `char`,
no VS16. `layout::a_lane_name_elides_and_pads_by_display_width` pins the lead and its one
space before the name, read off the composed bytes, as the service row's own test already
does.

Recorded in `docs/tui-style.md` §5 and the `Queue` row of its column table.

## Amendment (2026-09-10) — the section's slack moves from `Queue` to `Slots`, and the number field is retired

**Names and cost superseded** by the 2026-11-16 names amendment below: the sink headed `Slots`
here is `Usage`, `Parallelism` is `Capacity`, the lane lead is `≡`, and the section's cost is
47, not 50; the sink choice and the retired number field stand as written.

Two cosmetic faults the stretch above left standing, fixed together because they are the same
mistake: pad standing where the eye expects content.

**The slack sink moves to `Slots`.** `Queue` goes back to the 2026-09-06 content fit — the `🧵`
lead plus the board's widest lane name, floored at 6 and capped by what the section's 50 leaves
of the width — and `Slots` takes every cell of the remainder, floored at the 16 the bar, the
fence and the pips cost (`layout::queue_cols`, one fold answering both). The five columns and four gutters
still sum to the list's content width exactly and the header line still ends on the terminal's
right edge; what changes is *where* the dead pad goes. **This supersedes only the sink choice in
the amendment above**: the stretch itself, the section's floor, the `…` elision below it
and the two tables' separate ladders all stand as written.

It therefore **retracts** that amendment's second bullet ("weighted toward … the lane name,
which is also the only elastic one") and the **lane half** of its third: a lane name sizes the
section's first column again, so adding, dropping or renaming a lane slides the bar. The
**service half stands absolutely** — a service name reaches nothing in the section, at any
width. And the trade it takes back is the one the old content fit could never state: no lane
can move a `Parallelism`, `Held` or `Waiting` cell, because past the floor each count's origin
is the content width minus a constant. A lane row is one picture again — this wide, this much
held, this many stacked outside the door — instead of a name and a bar with half a screen
between them; the consequence the amendment above accepted ("at 400 columns a `builds` lane
sits some 340 cells left of its bar") is what is being paid back here.

**The two-cell number field is retired.** Each of the three counts was right-aligned inside a
fixed 2-cell field at its column's left edge, so a one-digit count painted one cell *right* of
its own header — `Parallelism` over ` 2`, `Held` over ` 1`, `Waiting` over ` 0` — and the
section read as three columns indented by one. **This supersedes the 2026-09-06 decision's
"each count is right-aligned inside its own fixed two-cell field"** — and the fence drawn under
it, whose counts each stand a cell right of their headers. Right-alignment buys stacking
magnitudes, which is what a *duration* column is for; a one-digit count has none to stack. The cells are plain
`to_string()`s now and `queue_compose`'s ordinary left flush does the rest, so
`docs/tui-style.md` §6's "every column flushes left" has no carve-out left. A two-digit count
(`MAX_QUEUE_PARALLELISM` is 32) takes its column's second cell and moves nothing.

Enforced by `layout::the_stretch_lands_only_on_the_usage_column` (the name column the content
fit and every cell of the stretch the sink's, at every width to 400),
`layout::a_lane_moves_only_the_bar_and_a_service_moves_nothing` (which asserts the counts'
origins *and* cells across a renamed, a dropped and an added lane, and that the bar did move —
so it cannot pass on a build with nothing elastic at all) and
`shell::the_queues_section_renders_its_own_table`, whose painted goldens carry a two-digit and a
one-digit count in the same screen column.

Recorded in `docs/tui-style.md` §6, and in the samples in `docs/configuration.md` and
`llms.txt`.

## Amendment (2026-09-11) — both of a lane's runs are fitted to the `Slots` sink

**Names and floor arithmetic superseded** by the 2026-11-16 names amendment below: the sink is
headed `Usage`, and with `Capacity` 8 cells wide the floor of 16 costs the section **47** past
its name column, not 50.

**Unknown width superseded** by the 2026-11-16 capacity amendment below: of the two lanes
"**Exactly two lanes still paint a blank field**" names, the one whose width the daemon has not
sent is none; the rest stands as written.

`Slots` became the section's slack sink the day before this (the amendment above), and neither
run noticed. The bar was still sized against a **constant** — one cell per slot for `1..=8`, and
**nothing at all** above that — so a lane of nine or more painted an empty field however wide
the column had grown, and the pips still stopped at four with a bare `+`. At 110 columns the
fixture's 12-slot lane spent ~65 blank cells saying nothing.

Both runs are now **fitted to the field**, through one fold (`layout::queue_run`): each draws
all of itself when it fits, and otherwise as many as fit beside a ` +N` naming exactly how many
it could not draw. A lane of any declared width up to `MAX_QUEUE_PARALLELISM` therefore draws
one cell per slot wherever the column has room, and a lane with forty stacked behind it draws
forty dots. Both may be cut in the same row.

This **supersedes** the two bounds, the pip glyph and the 14/48 floors, and nothing else. The
stretch, the sink choice, the separate ladders, the hue roles and the undifferentiated held cell
all stand as written above.

Decisions, not accidents:

- **The 8 and the 4 survive as the widths the floor pays for.** `QUEUE_BAR_MAX` and
  `QUEUE_WAIT_MAX` stop bounding what is drawn and stay only as the cells `QUEUE_SLOTS_MIN` is
  folded from — 8 bar cells, the 3-cell fence and the pip field's 5 — so the floor is **16**
  (was 14) and the section's cost past the name column **50** (was 48). `queue_cols`'
  arithmetic past the floor is unchanged, so no count's origin moves at any width: the two
  numbers move together and their difference does not.
- **The bar's budget is a reservation, not a remainder.** It is the field less the fence and the
  pip field's floor, computed without reading `waiting` — so a lane with an empty queue does not
  spread into the pip field, and a fire queueing or being admitted never redraws the bar. That
  stability is what the fixed pip field was bought for; fitting the bar to what the pips leave
  is explicitly refused.
- **The overflow mark carries its count.** ` +N` with a leading space, on either run. A bare `+`
  said only "more", and with two runs in one row it would have said it twice with no way to tell
  which. At the section's floor the mark costs the bar half its cells (`▯▯▯▯ +28`) — accepted:
  at that width the bar is a hint and the exact number stands two columns right.
- **The fence is drawn, and only when somebody stands at the door.** ` ╎ ` — U+254E between two
  spaces — is what keeps two `+N`s in one row from reading as one run. A lane with nothing
  waiting ends at its bar, so an idle board is still bar and pad.
- **The waiting pip becomes a round dot**, `∙` (U+2219) for `▪` (U+25AA): the square was the
  stopped-service icon's own base glyph, and a round mark reads as *not a slot* beside the two
  rectangles more plainly than a smaller square does. It is EAW Neutral, which its round
  neighbours are not — see the glyph paragraph above. The stopped icon (`▪` + VS16) is
  untouched, and a colocated test pins that the two are different glyphs. Superseded by the
  2026-11-16 diamonds amendment below: the pip is now the parked mark `◇`, which is
  *Ambiguous*.
- **A run that cannot draw one glyph beside its mark draws nothing** — no mark either, which
  would open the field with a space. Only a hand-built `QueueCols` reaches it; the fold is total
  so a skewed wire number saturates rather than underflowing.
- **Exactly two lanes still paint a blank field**: a paused one (`parallelism 0`) and one whose
  width the daemon has not sent. A lane wider than the field is no longer one of them.
- **The fence hues with the free cells** (the muted recede — it is nothing, like they are), and
  each `+N` rides its own run's style. `layout::SlotRanges` gains a fourth range for it, between
  `free` and `waiting`, so `shell::styled_partition` still gets four ascending, disjoint runs and
  the line reconstructs byte for byte.

Enforced by `layout::a_lane_draws_its_bar_and_its_pips_in_one_slots_field` (the fold, both
marks in one row, and the field-width invariant swept across the bar's regimes crossed with the
queue's), `layout::a_stretched_field_draws_a_whole_thirty_two_slot_lane`,
`layout::a_lane_lines_slot_ranges_address_its_glyph_runs` (the four runs, over a wide-CJK lane
name), `layout::the_section_glyphs_measure_the_cells_their_columns_budget` (the fence's width,
and that the pip is not the stopped icon), `shell::a_painted_lane_row_hues_its_held_free_and_waiting_runs`
(the fence recedes with the free cells, and the four-run partition rebuilds the line) and
`cli::e2e_top::top_lists_the_queue_lanes_and_moves_the_one_under_the_cursor`, which counts a
32-wide lane's full bar inside the header's own `Slots` column on a live daemon's 100-column PTY.

Recorded in `docs/tui-style.md` §5 and §6, and in the samples in `docs/configuration.md` and
`llms.txt`.

## Amendment (2026-09-11) — a bar-less lane draws its door and its waiting pips

**Glyphs superseded** by the 2026-11-16 diamonds amendment below: a held run drawn `▮` here is
now `◆` and a waiting one drawn `∙` (or `▪`) is now `◇`; the rules stand as written. Its `Slots`
field is headed `Usage` and its `Parallelism` cell `Capacity` (the 2026-11-16 names amendment
below).

**Unknown width superseded** by the 2026-11-16 capacity amendment below: the lane "whose width
the daemon has not sent (`?`)", the bullet "**The `?` lane follows the same rule**" and the
unknown lane in its *Enforced by* describe no lane, so a paused lane is the one bar-less shape;
the rules stand as written for it.

Supersedes the blank-field rule stated four times above: "Such a lane draws no fence and no
pips either, however many wait on it" (the `Slots` paragraph), "a lane above eight slots or of
unknown width still draws neither" (the 2026-09-09 adjacency amendment), "**A bar-less lane is
untouched**" (the 2026-09-10 hue amendment) and "**Exactly two lanes still paint a blank
field**" (the 2026-09-11 fitting amendment). The two shapes with no slots to picture — a
**paused** lane (`parallelism 0`) and one whose width the daemon has not sent (`?`) — still
draw no bar, but they no longer blank the whole field: they **open** it with the door and stack
their waiters behind it, `╎ ∙∙∙∙∙`, with nothing inside.

The objection the blank was chosen for was that pips alone under a `Slots` header would read as
slots outright. The **door** is the answer to it: `╎` is already the mark that says "what
follows is not a slot", and it was on the row for that job before this. Drawing it is therefore
what makes the pips safe to draw, and the blank was spending the row's entire picture to avoid
an ambiguity the door already resolves. Three things settled it:

- **A paused lane's queue is its whole story.** Nothing is held, nothing will start, and the
  only live fact on the row is the line growing outside the door.
- **The section contradicted itself.** `Waiting` read `7` while `Slots` said nothing at all —
  two cells on one row disagreeing about whether anything was going on.
- **The dashboard reaches this state.** `h`/`-` on a one-wide lane pauses it (f50cac28: a width
  of `0` is a width like any other, ADR-0079 §2h, and neither the key nor the daemon floors it),
  so the picture vanished on the keystroke that caused it.

The composition rules that follow from it:

- **The door has a field-leading spelling.** `layout::QUEUE_FENCE_LEAD` is `"╎ "`, two cells,
  beside `QUEUE_FENCE`'s `" ╎ "` — a field that *opens* on the door drops the leading space,
  because `queue_compose` flushes every cell left and a cell opening on a space breaks that
  flush, the same rule `queue_run` already keeps for a mark with no glyph before it. A const,
  not a `trim_start` at the call site: the width is arithmetic the pip budget reads. A colocated
  guard pins that the two spellings are the same door.
- **The field is blank in exactly one case**: no bar **and** nobody waiting, which is where
  blankness is honest. No door ever stands on its own.
- **The `?` lane follows the same rule**, because `waiting` is counted off the members badged
  `Queued` and owes nothing to the lane's width; it keeps its `?` under `Parallelism` and gains
  no hue and no glyph of its own.
- **Un-pausing re-cuts a long pip run.** A bar-less field spends two cells on its door where a
  barred one spends three, so `╎ ∙∙∙∙∙∙∙` at a width of `0` becomes `▮ ╎ ∙∙∙∙ +2` at a width of
  `1`. Accepted: the lane changed, so the picture is allowed to. Padding the bar-less field out
  to `QUEUE_BAR_MAX` first would fix the pips at a sub-column, but it reopens the gap the
  2026-09-11 amendment's adjacency rule closes and spends eight cells to picture a lane that has
  none.
- **No new glyph and no new hue.** The door hues with the free cells (the muted recede) and the
  pips with `▷ Queued`, exactly as they do behind a bar. `layout::SlotRanges` keeps its four
  runs: `held` and `free` stay empty at the field's own offset, `fence` covers whichever door
  spelling was composed, and `waiting` is still written from the field's end — still ascending
  and disjoint, so `shell::styled_partition` and `shell::queue_lane_spans` are untouched.
- **The bar's budget is still a reservation** computed without reading `waiting`. A bar-less
  lane has no bar to move, so letting its pips take the whole field costs that stability
  nothing.

Enforced by `layout::a_lane_draws_its_bar_and_its_pips_in_one_slots_field` (the drawn field at
five and one waiter, and the two cut runs that separate the two-cell door's budget from the
fence's), `layout::a_draining_narrow_paints_its_holders_and_a_zero_and_an_unknown_width_say_so`
(the three bar-less lines whole — a paused one, an unknown one, and the still-blank waiter-less
one), `layout::a_lane_lines_slot_ranges_address_its_glyph_runs` (the four runs over the new
shapes, the cut one included, on a wide-CJK lane name),
`layout::the_section_glyphs_measure_the_cells_their_columns_budget` (the lead's width, and that
it is `QUEUE_FENCE` trimmed) and `shell::a_painted_lane_row_hues_its_held_free_and_waiting_runs`
(the door's recede and the pips' step over `Ansi`/`Rgb`/`Plain`, and the line rebuilt byte for
byte), which keeps the blank leg too.

Recorded in `docs/tui-style.md` §6, `docs/configuration.md` and `llms.txt` — where the claim
that the lane keys stop at a width of one, already stale since f50cac28, is corrected with it.

## Amendment (2026-09-17) — a lane's bar pictures its holders, not its capacity

**Glyphs superseded** by the 2026-11-16 diamonds amendment below: a held run drawn `▮` here is
now `◆` and a waiting one drawn `∙` (or `▪`) is now `◇`; the rules stand as written. Its `Slots`
field is headed `Usage`, its `Parallelism` cell `Capacity`, and its sample's 🧵 lead is `≡` (the
2026-11-16 names amendment below).

**Unknown width superseded** by the 2026-11-16 capacity amendment below: the bullet "**An
unknown width draws its holders too**" and the unknown-width-holding runs in its *Enforced by*
describe no lane; the rules stand as written.

Supersedes two claims above by name: "The bar pictures **capacity** only" (the `Slots`
paragraph) and "At a width of **zero** and at an unknown width the bar paints **blank**" (the
paragraph below it). The bar draws one `▮` per **held** slot — one per fire holding the lane,
the ones past its declared width included — and then one `▯` per slot the declared width still
leaves free. So it is `max(parallelism, held)` cells long and **its solid run is always exactly
the `Held` count**.

The clamp it replaces, `filled = held.min(cells)`, made the bar contradict the cell three
columns to its right. `SlotState::held` "may briefly exceed `capacity` after a narrowing, which
admits nobody until it drains", and `QueueSlot::set_parallelism` states the reason in one line:
"**Narrowing never touches a live guard.**" So a lane the operator has just narrowed is a state
the engine produces by design, and the dashboard's `held` is an honest census of it
(`model::queue_lanes` folds the lane-mates badged `Busy`/`Checking` or still running a fire,
per the 2026-10-08 amendment). Under the clamp that row
read

```text
🧵 Shared::Develop   ▮ ╎ ∙∙∙∙∙          1             2      5
```

— one busy slot beside a `Held` of 2, and byte-identical to a saturated one-wide lane. The one
live fact the operator narrowed the lane to watch, *it is over capacity and admits nobody until
it drains*, was the fact the picture dropped. It now reads `▮▮ ╎ ∙∙∙∙∙`.

**The ambiguity this accepts, deliberately.** `▮▮` is drawn both by a two-wide lane fully held
and by a one-wide lane over-held by a second fire. The `Parallelism` cell beside it tells them
apart, and it is exact. That is the reverse of the old trade and the right way round: the bar
and the `Held` count can no longer disagree, which is the only thing the operator reads the bar
against. Colour cannot help — `docs/tui-style.md` §5 reserves colour for one meaning and the
`Slots` field **borrows** the badge vocabulary rather than owning a palette — so an
over-capacity holder paints in `badge_style(Badge::Busy, …)`, the accent the run's other `▮`
cells already ride.

The composition rules that follow from it:

- **No new glyph and no new hue.** `QUEUE_SLOT_HELD`/`FREE`/`WAITING` are still the whole
  vocabulary, and the cells past the width are ordinary held cells in the ordinary held style.
- **`SlotRanges` is untouched.** `held` covers more cells and `free` fewer; the four runs stay
  ascending and disjoint, so `shell::styled_partition` and `shell::queue_lane_spans` need no
  edit. An over-held lane's `free` run is **structurally empty**, since every drawn cell is
  held.
- **An unknown width draws its holders too.** `None` resolves to a capacity of `0`, so a `?`
  lane holding two fires draws `▮▮` where it drew nothing. Intentional: it is what makes the
  rule one sentence with no carve-out. The cell under `Parallelism` still reads `?` — the row
  does not know its width, but it knows what it holds.
- **A paused lane with a fire in flight is no longer blank.** `parallelism 0` with a holder
  draws that fire's cell and opens its pips on the **after-bar** door, like any barred lane.
  Paused holding nothing, it is as blank as before.
- **The field is blank in exactly one case**, narrowed from the 2026-09-11 amendment's: no
  capacity **and** no holder **and** nobody waiting.
- **An over-held bar too long for the field is cut**, never dropped: `queue_run` fits it like
  any other run and the ` +N` rides the `free` range alone, the shape a cut wide lane already
  takes.
- **The column geometry does not move.** The extra cells come out of the bar's existing
  reservation (`cols.slots - QUEUE_FENCE_W - QUEUE_WAIT_CELLS`), so no column widens and no pip
  is displaced by a fire the operator cannot see. A longer bar does re-cut a long pip run on
  that one row, exactly as un-pausing a lane already does (the 2026-09-11 amendment).
- **Nothing upstream changes.** `Parallelism`, `Held` and `Waiting` are already right and none
  of them moves; occupancy stays off the wire (ADR-0079 §2e), the info view keeps its bare
  lane-and-width suffix, and the engine still never evicts a live guard — this amendment paints
  what that produces.

Enforced by `layout::a_lane_draws_its_bar_and_its_pips_in_one_slots_field` (the `queue_bar_cells`
fold over both targets, the composed over-held bars, and the invariant fold asserting the solid
run *is* the `Held` cell at three field widths across the bar's and the queue's regimes),
`layout::a_draining_narrow_paints_its_holders_and_a_zero_and_an_unknown_width_say_so` (the
draining line and the paused-but-holding one whole, against the two still-blank ones),
`layout::a_lane_lines_slot_ranges_address_its_glyph_runs` (the over-held, cut-over-held,
unknown-width-holding and paused-but-holding runs, on a wide-CJK lane name),
`shell::a_painted_lane_row_hues_its_held_free_and_waiting_runs` (the extra `▮` in the same
style as the one inside the width over `Ansi`/`Rgb`/`Plain`, with the line rebuilt byte for
byte), which keeps the blank leg on its two lanes that hold nothing too.

Recorded in `docs/tui-style.md` §5 and §6, `docs/configuration.md` and `llms.txt`, whose `top`
mock gains an over-held lane.

## Amendment (2026-10-08) — a lane-mate stopped mid-run holds its slot until its run settles

**Glyphs superseded** by the 2026-11-16 diamonds amendment below: a held run drawn `▮` here is
now `◆` and a waiting one drawn `∙` (or `▪`) is now `◇`; the rules stand as written. Its
sample's 🧵 lead is `≡` (the 2026-11-16 names amendment below).

Supersedes the definition of `held` in the 2026-09-06 amendment, corrected in place above. The
census counted badges only, on the premise that `Starting` and `Stopping` mean `init` and
cleanup, which take no lane. A stop that lands **mid-run** breaks that premise: the service
wears `Stopping` for the whole drain, while the engine keeps the lane slot until the run ends.
That holds for a plain runner, and for a forge trigger, which takes the lane before its poll
and keeps it through the claim, every attempt and the terminal hook. Both dashboards then
under-counted the lane for as long as the drain lasted, and the bucketed quit (`68819dd1`),
which shows every draining service as `Stopping`, made that the whole of a quit.

Say `webshop.develop` is stopped mid-attempt. Its builder
keeps working for minutes, while `shared.develop` read

```text
🧵 shared.develop   ▮▮▯▯   4   2   0
```

with three runs holding it: `website.develop` and `lunchbox.develop` `Busy`, and `webshop`
`Stopping`. It now reads `▮▮▮▯ 4 3 0` through the drain and drops to 2 the moment webshop's run
settles.

So `held` counts a lane-mate badged `Busy` or `Checking`, **or** one with a run in flight.
The in-flight test is `CardModel::is_in_flight`, the predicate behind the quitting header's
`draining N in-flight`, so the board keeps one notion of a live run, not a third. A run is in
flight from `RunStarted`, through the switch to `Stopping`, until it settles ok, failed or
crashed. On a fresh attach it is seeded from the snapshot's `busy_ms`, which the daemon reports
from its run clock whatever the badge. An idle or armed service being stopped holds nothing,
and neither does one running its cleanup after its run settled.

Two windows are accepted, not fixed:

- **A `Checking` beat stopped mid-poll** holds the lane with nothing in flight. The badges
  cannot tell it apart on attach and the poll is short, so it stays uncounted.
- **A fresh attach during post-run cleanup** may count the stopped member held until it reads
  `Stopped`: the daemon keeps reporting a busy elapsed until the service settles. A client
  attached live clears the run when it settles and does not over-count.

Still no wire field and no daemon-side lane sample: `held` stays the board's own count, and
the bar's glyphs, hues and widths do not change — only the count feeding them. web-top's lanes
fold (`@afkd/web_top` `fold.mjs` `queues`) mirrors the rule, since it must match afkd top.

Enforced by `model::a_lane_mate_stopped_mid_run_holds_its_slot_until_the_run_settles` (an
operator stop and a quit drain, each settled ok and failed, and an armed mate stopped with no
run) and the e2e `top_counts_a_lane_mate_stopped_mid_run_as_held_until_its_run_settles` (a real
daemon's run stopped mid-flight reads `Held` 1 under `Stopping`, then 0 once it settles).
`docs/configuration.md`'s "one solid cell per run holding the lane" already described this.

## Amendment (2026-10-28) — the section reads the daemon's lanes

Supersedes the board census of the 2026-09-06 and 2026-10-08 amendments, corrected in place
above. A `with queue(…)` block (lang-design) takes a place on a lane for one block of a run, and
the run it belongs to may be on no lane, or on another. No card badge says that: the run's
service reads `Queued (waiting on heavy)` while its block waits, and `Busy` while the block
holds the lane, on a service whose own `queue` names no lane at all. A census of badges then
missed the block's hold and its wait, and never listed a lane only blocks reach. `afkd queue`
read the same blind spot off the snapshot's per-service `queue`, so `afkd queue gpu` refused a
declared lane outright.

So the counts are the daemon's. The attach snapshot carries `lanes`, every lane the config
declares with its capacity and how many places are held and how many takers wait, read off
the queue registry under the host lock (`QueueRegistry::readings`), and the daemon broadcasts
the whole table as `meta.lanes` on ADR-0080's one-second host tick, only when it differs from
the last one sent, or after an attach whose snapshot read another one. `afkd queue` and the
section read that one table; a lane a slot was minted for that no config declares stays out,
as one a reload stopped declaring does.

**The window this accepts.** The service rows are event-driven and the band is sampled, so
the band can trail the rows above it by up to a second: a run that just took its lane can
read `Busy` above a lane still showing the place free. The 2026-09-06 choice of board counts
existed to make that disagreement impossible, but it could not see a block, so a second of
lag is the price of a count that is right. The snapshot is read live, so `afkd queue` has no
lag. A `QueueCapacity` broadcast still moves the band's capacity on the frame it lands, so a
`+` shows at once. The 2026-10-08 case, a stopped member whose run still holds its slot, is
now the slot's own count: the guard is held until the run settles (`QueuedRunner`), and the
model test that pinned the badge rule is gone with the rule.

Enforced by `queue::readings_list_the_declared_lanes_with_their_slot_counts` (the census,
undeclared and reload-dropped lanes left out), `host::the_snapshot_and_the_lanes_broadcast_read_the_declared_lanes`
(the snapshot's table, a change broadcast once, an attach that read a passing state re-sent),
`top::the_band_counts_a_blocks_hold_and_wait_off_the_snapshots_lanes`,
`model::queue_lanes_read_the_daemons_table_not_the_badges`,
`parity::the_queue_reads_and_the_band_read_one_lane_table`, and the e2e
`with_queue_lanes_are_listed_and_counted_while_a_block_waits` (on a real
daemon: `afkd queue` lists `gpu`, `afkd queue gpu` reads `1`, the snapshot counts the block's
wait on `heavy`, and `meta.lanes` brings the counts back to zero).

## Amendment (2026-11-08) — the busy lens names itself on the lens row, not in a footer key cell

Supersedes the footer cell of the 2026-09-04 amendment. The list footer is now five fixed keys
drawn as badges, `t run now`, `o output`, `Enter peek`, `x stop` and `? help`
([ADR-0026](0026-service-control-seam.md)'s 2026-11-07 amendment), and `b` is not one of them,
so the `b busy ○` / `b busy ●` cell is gone from the service-row, group-header and
no-selection arms alike.

A lens that is on names itself on a row of its own above the badges, as its state and the key
that clears it: `busy only (b)`, and with a confirmed filter `/needle (esc) · busy only (b)`
(`layout::lens_affordance`, `docs/tui-style.md` §7). The key is the bound one, lowercased, and
an unbound clear key drops its parenthetical. With the lens off the row is not drawn, so there
is no `○`. That row is now the one new state readout the 2026-09-04 amendment counted, and
there is still no header counter.

It also takes over the load-bearing job the cell had. On a board the lens has emptied, the row
is the one thing naming the key that clears the lens, so on a terminal so short the footer gets
one row, the row takes that row over the badges.

Enforced by `shell::the_lens_affordance_rides_a_row_above_the_badges` (a filter and the lens
both on: the row reads `/stäub (esc) · busy only (b)` above the badges on every palette, and
alone at one footer row).

## Amendment (2026-11-16) — a lane's runs are the services' diamonds

Supersedes the held and waiting glyphs of the `Slots` field (headed `Usage` on today's board),
and nothing else about it. A run holding the lane is drawn `◆`, the executing mark
(`Mark::Executing`), and a run waiting at its door `◇`, the parked mark (`Mark::Parked`): the
two marks a service row wears running and parked, read from `Mark::glyph` (cf7ff3bd), so the
field cannot drift from the rows. A lane three wide, holding two runs with four at its door,
reads `◆◆▯ ╎ ◇◇◇◇`, two services running and four waiting at a glance, where it read
`▮▮▯ ╎ ∙∙∙∙`, a bar and a run of dots in shapes the board above it draws nowhere else.

The passages it supersedes, each marked in place and otherwise not edited:

- the 2026-09-06 section's sample and its `Slots` paragraph ("one `∙` pip per lane-mate badged
  `Queued`", "Two lanes reading `▮▮▮`"), and its glyph paragraph's claim that `▮` and `∙` are
  EAW **Narrow/Neutral**, with the sentence making `∙` "the deliberate pick among the small
  marks";
- the 2026-09-10 hue amendment's held `▮` and waiting `▪`;
- the 2026-09-11 fitting amendment's bullet "**The waiting pip becomes a round dot**";
- the `▮` and `∙` in the samples and prose of the 2026-09-11 door, the 2026-09-17 and the
  2026-10-08 amendments, which drew the board of their day.

Every rule those passages state stands, drawn in the new glyphs: both runs fitted to the field
with ` +N`, the door, one held cell per holder past the declared capacity, the blank field's
one case.

What does not change:

- **The lane's own hues.** A held `◆` takes `badge_style(Badge::Busy, …)`, `▶ Busy`'s accent,
  and a waiting `◇` `badge_style(Badge::Queued, …)`, the pre-run step, as the 2026-09-10 hue
  amendment set them, not `shell::mark_style`. So a waiting `◇` never wears a parked row's
  mark blue or a troubled row's red. The field borrows the marks' shapes and keeps the badge
  roles' colours.
- **Free capacity stays `▯`**, EAW Neutral, in the free cells' own receding look. It is none of
  the marks, so free capacity never reads as a service.
- **The door stays `╎`**, and it now does more of the work. The waiting run is a diamond the
  size of a held one, so the door, and no longer a smaller glyph, says a waiter is not a bar
  cell. It is already drawn whenever somebody waits (the two 2026-09-11 amendments).
- **No geometry moves.** Each diamond is one `char` counted one cell, so the field's ranges
  (`layout::UsageRanges`), the bar's reservation, the floors and every count's origin are
  unchanged.

**The CJK-width trade.** `◆` (U+25C6) and `◇` (U+25C7) are East Asian *Ambiguous*, which the
2026-09-06 glyph paragraph picked `∙` to avoid. A CJK-wide terminal draws them two cells, so
there a lane's diamonds overrun the field and push its counts right, and a longer run pushes
them further. That reason no longer holds for these two glyphs. They are the service rows' own
marks, which carry the same caveat (`docs/tui-style.md` §5), so on such a terminal a lane
widens exactly as a row does. This is the best-effort guarantee the glyph-width discipline
above gives `●`, on the same terminals. A Narrow look-alike would keep the cells and lose the
point: a lane would draw a glyph no service wears. `▯` and `╎` stay Neutral, so free cells and
the door keep the full guarantee.

Enforced by `layout::a_lane_draws_its_bar_and_its_pips_in_one_usage_field` (the diamonds, the
door and the free cells drawn in one field),
`layout::a_lane_lines_capacity_ranges_address_its_glyph_runs` (the four runs, over a wide-CJK
lane name), `layout::the_section_glyphs_measure_the_cells_their_columns_budget` (each held and
waiting cell measures what its mark measures, narrow and CJK-wide, and the free cell is none of
the marks), `shell::a_painted_lane_row_hues_its_held_free_and_waiting_runs` (the diamonds
in the lane's hues, not a row mark's, in all four palettes), and the e2e
`top_shows_a_poller_beats_lane_wait_as_queued_then_checking_then_a_live_countdown`, where a
real daemon's `heavy` lane draws its holder `◆` and its waiter `◇` behind the door.

Recorded in `docs/tui-style.md` §5 and §6, and in the lane samples in `docs/configuration.md`
and `llms.txt`.

## Amendment (2026-11-16) — the section's columns are `Usage` and `Capacity`, and a lane leads with `≡`

Supersedes the section's column names, its lane lead and its cost, and nothing else about it.
The section reads

```text
Queue       Usage              Capacity   Held   Waiting
≡ ops.gpu   ◆◆▯ ╎ ◇            3          2      1
≡ ops.io    ◆ ╎ ◇◇◇◇◇◇◇◇◇      1          1      9
≡ bulk      ▯▯▯▯ +28           32         0      0
```

where the 2026-09-06 section drew `Slots` and `Parallelism` over 🧵 leads.

**`Slots` is `Usage` and `Parallelism` is `Capacity`.** "Slot" named two things, a service's
code slots and how many runs a lane admits at once, so the language took "capacity" for the
lane sense (`queue slots N` became `capacity N`, c782e116) and "slot" means only a code slot.
That commit headed the bar `Capacity`, which put a capacity bar beside a `Parallelism` column
holding the same number. So the bar is headed `Usage`, what the lane is using, and the number
`Capacity`, the lane's size, as it reads wherever it is shown (40b6e7ba).

**The cost past the name column is 47.** `Capacity` is its label's 8 cells, three narrower than
`Parallelism`'s 11, so `Held` and `Waiting` move three cells left and the `Usage` sink gains
them. With `Usage` at its floor of 16 the section costs `3+16+3+8+3+4+3+7` = **47** cells past
its name column, where it cost 50, and a lane named `ops.gpu` needs `9 + 47 = 56` columns for
its row to paint whole. The floor's derivation, the elision below it and every count's fixed
origin past it stand as written.

**A lane leads with `≡`.** The service rows wear the one-cell text marks `◇`, `◆` and `▫` where
they wore the two-cell diamonds, and the lane leads with `≡` (U+2261), one cell, "a lane among
the text marks above it", where it led with 🧵 (050f8918, at 24-bit). Drawn at 24-bit alone,
the marks changed with the colour depth, and top still drew the emoji at 16 colours and under
`NO_COLOR`; they are one set at every depth, and so is the lead (0d915f58). The list's and the
section's names each sit one cell further left.

- **The identity cell's rule stands**: a glyph, **one** space, the name, as the 2026-09-10 lead
  amendment set it. `≡` is a single `char` with no VS16, so it needs nothing from
  `shell::pin_wide_glyph_widths`.
- **The lead is still a budgeted width.** `QUEUE_LANE_PREFIX_W` is `layout::queue_prefix_w`,
  the lead's measured width plus its space: **2** cells, not 3. The prefix is 4 bytes, not 5,
  and its byte length is not its width, so the name's byte range is composed from the prefix.
- **The CJK-width caveat.** `≡` is East Asian *Ambiguous*, like the marks and the `●` the
  glyph-width discipline above caveats, so a CJK-wide terminal draws it two cells and a lane's
  name shifts one cell right there, as a row's name does.
- **No traffic light still holds.** A red-bearing lead such as 🚦/🚥 is still refused; the
  reason lives in `docs/tui-style.md` §5, not on the const.

The source names followed: `Meta::QueueParallelism` is `Meta::QueueCapacity`,
`layout::SlotRanges` is `layout::UsageRanges`, `QUEUE_SLOTS_MIN` is `QUEUE_USAGE_MIN`,
`MAX_QUEUE_PARALLELISM` is `MAX_QUEUE_CAPACITY`, `QueueSlot::set_parallelism` is
`QueueSlot::set_capacity` and `QUEUE_LANE_PREFIX_W` is `layout::queue_prefix_w`, and the paused
lane the passages above write `parallelism 0` is `capacity 0`. Those passages cite the names of
their day.

The passages it supersedes, each marked in place and otherwise not edited:

- the 2026-09-06 section's sample, its column names and widths (`Slots`, `Parallelism`, the
  constant 11), its 50-cell cost paragraph, and its glyph paragraph's three-cell lead;
- the 2026-09-09 adjacency amendment's `Slots` and `Parallelism`;
- the 2026-09-10 hue amendment's `Slots` field;
- the 2026-09-10 lead amendment: the 🧵 lead, the two-cell service diamonds,
  `QUEUE_LANE_PREFIX_W` at 3 and the 5-byte prefix, and its "No traffic light" paragraph's
  claim that the reasoning lives on the const;
- the 2026-09-10 slack amendment's `Slots` sink, its 🧵 lead and its 50;
- the 2026-09-11 fitting amendment's `Slots` sink and its floor arithmetic ("**50** (was 48)");
- the `Slots`, `Parallelism` and 🧵 in the 2026-09-11 door, the 2026-09-17 and the 2026-10-08
  amendments, which drew the board of their day.

Enforced by `layout::the_sections_columns_cost_the_forty_seven_the_docs_quote` (the five labels
and the 47), `layout::the_marks_measure_one_cell` (`≡` one cell, as each mark is, its prefix
two), `layout::a_lane_leads_with_its_one_cell_glyph_at_every_depth`,
`layout::a_lane_name_elides_and_pads_by_display_width` (exactly `≡ ` before the name) and
`layout::the_documented_lane_lines_are_ones_the_layout_can_draw`, which pins the manuals'
sample to the composer's own output.

Recorded in `docs/tui-style.md` §5 and §6, and in the samples in `docs/configuration.md` and
`llms.txt`.

## Amendment (2026-11-16) — a lane's capacity is always known

Supersedes the lane of unknown width, and nothing else about the section. The section reads the
daemon's lane table (the 2026-10-28 amendment above), and every lane in it carries its capacity
(`LaneReading::capacity`, a bare `usize`), so the section knows every lane's capacity. 57171633
(2026-10-31) carried it as a bare `u32` for that reason: "The band reads the daemon's lane
table, which always carries a capacity, so the unknown-capacity `?` cell could no longer
occur." `QueueLane`, `queue_bar_cells` and `queue_lane_line` take a `u32`, and the `?` cell, its
tests and the manuals' `?` phrases went with it. A card's own `queue_capacity` stays optional,
as the wire sends it, but the section does not read it. No amendment recorded the change on its
day; this one does.

So the `Capacity` cell always holds a number, `0` for a paused lane, and a lane that draws no
bar and holds nothing is a paused lane, the one such shape. Every rule the passages below wrote
for the two bar-less shapes stands for the paused one: it opens its field with the door and
stacks its waiters behind it, a fire still in flight draws its cell, and the field is blank only
when there is no bar **and** nobody waiting.

The passages it supersedes, each marked in place and otherwise not edited:

- the 2026-09-06 section's "and at an unknown width" in its blank-bar paragraph, and that
  paragraph's sentence making an unknown width read `?` under `Parallelism`;
- the 2026-09-09 adjacency amendment's lane "of unknown width";
- the 2026-09-10 hue amendment's unknown width (`?`) in "**A bar-less lane is untouched**";
- the 2026-09-11 fitting amendment's second lane in "**Exactly two lanes still paint a blank
  field**", one whose width the daemon has not sent;
- the 2026-09-11 door amendment's lane whose width the daemon has not sent (`?`), its bullet
  "**The `?` lane follows the same rule**", and the unknown lane in its *Enforced by*;
- the 2026-09-17 amendment's bullet "**An unknown width draws its holders too**", and the
  unknown-width-holding runs in its *Enforced by*.

Enforced by the types: `QueueLane::capacity` and the `capacity` that `queue_bar_cells` and
`queue_lane_line` take are a `u32`, so no lane line can be composed without a number. And by
`model::queue_lanes_read_the_daemons_table_not_the_badges`, whose lane rows read each lane's
capacity off the daemon's table, and
`layout::the_documented_lane_lines_are_ones_the_layout_can_draw`, which pins the manuals' lane
samples, every `Capacity` cell a number, to the composer's own output.

Recorded in `docs/tui-style.md` §6, whose `Capacity` cell is "the lane's capacity, `0` for a
paused lane", and `docs/configuration.md`, both since 57171633.

## Relates / supersedes

- **[ADR-0024](0024-interactive-tui-dashboard.md)** — supersedes its **UI** (the card
  grid, the manual draw, the `r` key); its **observer seam** and `run -i` wiring stand.
- **[ADR-0026](0026-service-control-seam.md)** — supplies the `s`/`S` semantics and the
  `stop`/`exiting` badges this view renders.
- **[ADR-0027](0027-log-capture-seam.md)** — supplies the `l` log view this view opens.
