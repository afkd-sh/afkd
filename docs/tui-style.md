# TUI style contract

The single "one thing to read" before you touch an `afkd top` render surface
(list / run (the combined tree+log view, [ADR-0071](adr/0071-split-run-view.md) and
[ADR-0076](adr/0076-one-pane-output-view.md)) / info / footer / help / modal /
flash). It states the
rule per style dimension and points at *where it is enforced* — a colocated
`#[cfg(test)]` drift guard, not review discipline. Add a surface, copy the
nearest guard.

This is a **contract**, not a tutorial: each dimension is one rule plus its
enforcement pointer. Casing has its own ADR ([ADR-0032](adr/0032-tui-status-text-casing.md));
this note cites it rather than restating it.

## 1. Casing

Status *values* (Badge state words, column/field labels) are **Title Case**;
help-overlay *descriptions* are **Sentence case**; connector prose, key hints,
the brand `afkd`, and inline config-state *tags* (`orphan`/`stale`) are
**lowercase**. A config-state word is capitalized as a help-overlay *description*
but lowercase as an inline *tag* — casing follows the **role**, not the word.
The authority is [ADR-0032](adr/0032-tui-status-text-casing.md) (incl. its
overlay-dialog key-hint amendment). A **dialog title** is Sentence case — see §8.

*Enforced by* `legend::assert_title_case_labels` — the one source guarding all
five Title-case label sets: `Badge::label` (`model.rs`), `Column::label` and
`QueueColumn::label` (`layout.rs`), the info-view **section headers + field
labels** (`infoview.rs`), and the host-load strip's segment labels
(`layout::LOAD_CPU_LABEL`/`LOAD_MEM_LABEL`/`LOAD_NET_LABEL`, see below). The
info view groups its rows into bold-headed sections (`Overview` / `Trigger` /
`Activity` / `Usage` / `Health`, `infoview::Section`),
laid out across the body as a responsive **multi-column grid** (`render_info`):
two columns when the terminal is wide enough — sections packed greedily onto the
shortest column — degrading to a single column when narrow, never clipping a long
value. Within and across columns a **blank spacer** sits before every section but
the first (in its column), every `Field` value aligns to one **page-wide** label
column, and the short Usage counters pair **two-up** (`Runs`/`Tokens`,
`Cost`/`Stats`) via `infoview::Row`. The `Trigger` section names the kind on a
`Kind` row, then the structured config keys. Both the headers and the fixed field
labels pass this guard. It rejects an all-lowercase label; it is applied only to
label sets that are Title-case by contract, never to the deliberately-lowercase
key hints, config-state tags, or the **structured trigger sub-field values** —
those echo the config vocabulary verbatim (`09:00`, `1m..3m`, a board name), the
lowercase-data exemption. The `Queue` row's value takes it too: the level in
`ops::heavy (normal)` is the config word (`low`/`normal`/`high`), not a label.
Their *labels* are not exempt: `trigger_rows` runs each config key through
`infoview::pretty_key`, so they render `Board`, `Pick from`.

The host-load strip's `CPU` / `Mem` / `Net` (ADR-0080) are **field labels** and
take Title Case like every other label on the surface. Each one *precedes* the
reading it names (`CPU ▃▃▄  38%`), which is what a label does; the header's `tok`
is a **unit**, and a unit *follows* its number (`15.8M tok`) — so `tok` stays
lowercase and the old exemption that grouped the strip with it is withdrawn.
`CPU` is uppercase throughout because it is an **initialism**, not a word: an
initialism keeps its capitals inside Title Case (`Next Run`, but `CPU Load`), the
way `PID` or `URL` would. `Mem` and `Net` are abbreviated words, so leading
capital only. `Net`'s `↓`/`↑` are data, not label.

*Enforced by* `layout::the_strip_labels_are_title_case`, which runs the three
consts through `assert_title_case_labels` and pins their drawn widths at 4/4/5
cells, so a respelling that re-slices the trend lanes fails there rather than in
the strip's goldens.

The list's `Trigger` cell is likewise **not** data: it is a **described cadence**
authored by afkd (`headless::trigger_label` — `Daily at 02:00`, `Every 10m`,
`Manual`), so it is Title Case, outside ADR-0032's "true connector prose and data
values remain lowercase" clause. The config words it replaces (`daily`,
`github_pr`) were data; the phrase that names the schedule is a label. Only
the facet inside it — the time or duration — stays verbatim from config.

**The status line** — the transient line a flash puts in the footer — has one grammar and
three classes, told apart at a glance. An **ack** says the press reached the daemon: verb
first, present participle, the confirm modal's `{Verb} {count} {noun}` shape counting what
reached the wire (`Starting deploy`, `Force-stopping 2 stuck services`, `Reloading config`).
A **report** is a fact about the daemon, subject first in Title case (`Queue ops ·
parallelism set to 4`, `Queue ops paused`, `Config reloaded · 1 added, 2 changed`). A
**refusal** says nothing happened: it opens with `✕ `, then sentence case — unless it opens
on a service or lane name, which is data and stays verbatim (`✕ Nothing is selected`, `✕
deploy is stopped`). Daemon-minted prose rides behind the glyph as it arrives (`✕ Queue ops
does not exist`). A state word *inside* a refusal is the badge's word **lowercased** (`is
stopped`, `is already idle`): there it is the sentence's complement, not a status value in a
cell — the one exception to the Title-case state word above. No line ends in a period, none
carries a parenthetical, and `·` is the one separator.

The info view's `State` row for a **multi-copy family** (ADR-0047 #8, as amended
2026-10-20) is prose of the same kind, so it takes the same exception: `3 copies: 2 busy,
1 idle` counts the copies in each state, the badge words lowercased as complements, most
urgent first (`Badge::urgency`), one composer (`family::copies_breakdown`).

*Enforced by* `notice::tests::the_grammar_holds_for_every_notice`, which walks the
`NoticeKind::ALL` census (a new `Notice` variant fails to compile until it is listed), and,
at the daemon's end, `headless::tests::reload_summary_speaks_the_status_line_grammar`.

## 2. Key-hint rendering

Keys whiten **structurally** via the `Hint` enum (`legend.rs`) — the key *is*
the `keys` field, styled by the shell — with **no brackets** anywhere (the `[y]`
modal holdout is retired). One canonical named/modifier-key vocabulary:
`Ctrl+X` (letter uppercased — and unambiguous, because the binding grammar admits
only the lowercase spelling: `ctrl-U` is a load error), `Enter` / `Space` / `Esc` /
`PgUp` / `PgDn`; literal single letters stay lowercase (case is semantic), with
`g/G` and `H/L` the deliberate semantic-capital exceptions. Define the glyphs once;
reference them from every surface.

Every displayed key glyph is **sourced from the effective keymap** through
`keys.rs` (`Keys::primary`/`all`/`pair`, keyed by an `act::` action const), so a
`keys { }` rebind moves the footer and help overlay with dispatch; the
chord→glyph map there is the canonical vocabulary above. Only *composition*
(the `/` joiner, the ` or ` tail, the two-space movement gap) and the labels stay
literal — and that includes a key named inside prose (`/ filter:`, `(esc)`), which
is a key like any other. Prose that names an **operation** instead is not a key and
does not track a rebind: the 🕸️ legend note deliberately reads "restart to adopt",
naming what the operator must do to a live service rather than which key does it —
don't "fix" it back into a keystroke. An **unbound** action renders **no hint at all**:
there is no glyph to print, and a footer never advertises an unpressable key. A key that
*is* bound but whose gate is closed for the current selection is a different case — it is
rendered **dim, never dropped** (§5, §7, ADR-0026 as amended), because the glyph exists and
only this instant's state withholds it. A
confirm dialog's accept hint is labeled with the **bare verb** — see §8.

*Enforced by* `legend::assert_canonical_key_glyphs` — forbids the lowercase
forms (`ctrl-`/`enter`/`esc`/`pgup`/`pgdn`) and any `[`/`]` bracket in a
`Hint::Key` cell. Scoped to the `keys` field, so the deliberately-lowercase
`(esc)` filter affordance (a `Hint::Bare`) is untouched. Called from every
footer surface (`layout.rs` / `treeview.rs` / `logview.rs` / `infoview.rs`) and
the help overlay (`help.rs`), so coverage is total.

## 3. Terminology — one word per concept

verb **run** (a trigger runs a service) and noun **run** (the execution);
**Fails** / **Failures** (run failures) vs. **errors** (swallowed
diagnostics); **orphan** vs. **stale** (the two reconcile markers, 🪦/🕸️);
**Activity** / **Last Activity** (the last-**run**-output age signal — output
outside a run, such as the boot lifecycle's narration or `init`/`cleanup`, does
not count; the run elapsed rides the `▶ Busy` badge, not this column, ADR-0030).
One concept is never spelled two ways across surfaces.

*Enforced by* the info-view `!header.contains("Errors")` guard (`shell.rs`) plus
the shared render fixtures; the info view says `Failures` (`infoview.rs`) and
`Last run` consistently.

## 4. Duration / number formatting

Pick the right formatter for the surface — **do not reinvent** one. They diverge
**on purpose**:

- `layout::format_elapsed` — two-unit word form, secs dropped above the hour
  (`1m 30s`, `43m`); feeds the list `Last Activity` age (a bare `{age}` — the
  past-facing header carries the direction, so the cell spells no suffix), the
  `▶ Busy {elapsed}` badge in the `State` cell (ADR-0030 — the run elapsed rides
  the badge, not the age cell), **and** the FUTURE-side `Next` countdown — bare
  in the list cell (`1m 40s`, the twin of the age beside it), wrapped only by the
  info view's `Next run` row as `HH:MM (in 1m 40s)` (ADR-0070 §3, amended — the
  `Next` cell's own coarse formatter was deleted, not aliased). One formatter, no
  fourth variant. Which *edge* those two list cells flush to is §6.
- `logview::format_elapsed` — clock `MM:SS`; the log follow tail. (Same name as
  `layout::format_elapsed`, **different shape** — the name clash is documented on
  the layout fn, not a bug; do **not** "unify" them.)
- `treeview::format_took` — the run-tree node's `took` duration.
- `infoview::format_hms` — a wall-clock time-of-day stamp.
- `layout::format_bytes` — a byte magnitude on powers of **1024**, one decimal
  below ten (`9.7G`), none at or above (`16G`), suffixes `k`/`M`/`G`/`T` and a
  bare integer below 1024. **One** formatter for both halves of the host-load
  strip (ADR-0080) — the memory pair and the two rates, which append `/s` — so a
  strip can never spell one magnitude two ways. `format_tokens`' discipline, one
  base over: tokens are counted in thousands, bytes in kibibytes. The strip's
  trend rung interpolates it at a **fixed four-cell minimum** (`{:>4}`, as the cpu
  percent is padded), so a magnitude crossing cannot shift the row sideways and
  re-slice the lanes under it; the pad is a minimum, never a clip — the row's shed
  ladder measures what it drew. `mem_total` is exempt: it is fixed per host, so
  padding it would widen the row for nothing.

Number tokens format consistently: counts `15.8M tok`, cost `$25.33`.

*Enforced by* the per-formatter unit tests colocated with each fn; the
"duration formatters diverge" note on `layout::format_elapsed` records the split.

## 5. Glyph / icon / color vocabulary

Coherent single-sourced families: the Badge state glyphs (`Badge::glyph`), the
kind glyphs, the status (ST) glyphs, the 🔹/🔸/🔷/🔶 diamonds and their ▪️
switched-off sibling (`layout::card_icon`), the 📦/📜 group icons
(`layout::group_icon`) and the queue lane's 🧵 lead
(`layout::QUEUE_LANE_GLYPH`) — every identity cell on the list is one of them,
an icon and **one** space before the name — the eighths ladder `▁▂▃▄▅▆▇█`
(`layout::TREND_LADDER`) every host-load trend lane draws on, and the `!`/`*`
sigils. The strip's weight rule is the ladder's companion: each lane's **newest**
cell and the value it produced are the only lit runs on the row, so the eye lands
on "now" without a second hue (ADR-0080 §2). Color means **one** thing (the badge-palette philosophy: restrained,
earned — red = broken, one accent, a grayscale ladder); a signal is not dyed two
ways. That rule reaches the icon family too: a glyph that carries **red** in it
(🚦/🚥 for the lane lead, say) is refused however apt, because a standing red on
a healthy row reads as an alarm that never clears. Every coherence claim must
hold under `NO_COLOR` too (bold / dim / glyph carry it).

The **state vocabulary** is eight words, each with one glyph and one accent —
`◌ Starting` and `■ Stopping` yellow (transitional), `● Idle` gray, `▷ Queued`
and `◎ Checking` the accent's dim **pre-run step** (spelled per depth below),
`▶ Busy` bold in the accent itself (the one accent), `□ Stopped` dark
gray, `✕ Crashed`
red+bold. Shape carries meaning inside it: circles arm, squares tear down — a
poller's beat looking at its board is still arming, so `Checking` takes the
hollow-target circle — and hollow-vs-filled is that axis one step further: `▷` is
`▶`'s hollow twin, so a
run waiting at its `queue` lane's door reads as work that exists but is not
running. What the two pre-run states are *spelled* in depends on the depth: at
`ansi` they share `Busy`'s cyan at DIM, because sixteen colours hold no darker
one to name, so there the DIM alone tells the tier apart; at `truecolor` they
take a darker step of the accent (`#298ab9`) and keep the DIM over it, so the
tier stops resting on an attribute a terminal is free to ignore. Either way
`Busy` stays the only thing that shouts — at 24-bit by hue *and* weight.

The `Queues` section's `Capacity` field **borrows** that vocabulary rather than
owning a palette of its own: a lane's bar pictures its members, so a held `▮` is
the accent a `▶ Busy` lane-mate wears, a waiting `∙` the pre-run step a
`▷ Queued` one wears, and a free `▯` is nothing, so it takes the muted recede —
as does the `╎` fence between the two runs. A held `▮` is drawn once per
**holder**, the ones past the lane's declared width included (a narrowing never
evicts a live guard, so a draining lane holds more than it is wide), and every
one of them takes `▶ Busy`'s accent: the field gains no fourth glyph and no hue
of its own for them, and the `Parallelism` count beside the bar is what tells an
over-held lane from a full wider one. Each run's own ` +N` overflow mark
rides that run's style, which is what keeps two marks in one row legible as two.
`shell::queue_lane_spans` **asks** `badge_style`/
`recede_style` for all four, so re-hueing a badge moves the bar with it and no
`Color` decision leaves `tui::palette`. A held cell is deliberately
undifferentiated between `Busy` and `Checking` — the bar is a count, not a census
(ADR-0025). Nothing else on the line moves, and `NO_COLOR` gains no new posture:
the glyph shapes and the one-space gap between bar and pips still carry the
distinction on their own, with `BOLD` on held and `DIM` on the pips beneath them.

The footer's key cells carry a **third weight** below its two, on the
grayscale/weight ladder and with no new hue: a key the selection cannot take
right now paints `DarkGray` + `DIM` on its key cell **and** its label
(`shell::hint_line`), against the live cell's `White` key over a `DIM` label.
That is the same de-emphasis `shell::recede_style` already gives a receded
`Last Activity`/`Next` cell, and that the whole `Stopped` **row** takes
(`shell::row_line_style`, at its own `□ Stopped` badge's weight — so the row
reads as one switched-off thing rather than a quiet badge on a loud line), so it
stays inside the existing muted vocabulary. Under `NO_COLOR` it degrades to "the
key is not bold" — the live key keeps its `BOLD`, the unavailable one drops it,
and no `DarkGray` is emitted — so the cue rides weight wherever hue is
unavailable; the stopped row keeps its `DIM` there for the same reason, since a
row with no palette has nothing else to recede with.

That row recede has exactly three standing exemptions. The tree guide
(`shell::connector_style`) and the ▪️ switched-off icon keep full weight — the
guide so the group's column runs unbroken down a stack of stopped members, the
icon because it is emoji-presented and self-styling — and the **selected** row
lifts the recede entirely, badge included: `DarkGray` sinks into the selection
bar and `DIM` under `REVERSED` is no better, so the one row the operator is
looking at gets legibility, and still says "off" by shape (`□ Stopped`, the ▪️
icon, the blank `Next Run`).

The glyph *maps* are single functions, so a surface reads the vocabulary rather
than hand-spelling it.

A **multi-copy family**'s row adds one mark to the identity cell and one fact to the state
cell, both plain text in the cell's own style: ` ×N` after the name counts its live copies
(`develop ×3`, `family::COPIES_MARK`), and a busy family's badge carries its share between
the label and the elapsed (`▶ Busy 2/3 4m 10s`, `family::busy_share`). The share is why a
board holding a family widens the `State` column to 21 cells
(`shell::FAMILY_STATE_COL_WIDTH`), taken out of `Service`. `×` (U+00D7) is East Asian Width
*Ambiguous*, under the same best-effort single-width caveat `Badge::glyph` documents for
`●`/`▶`.

### Colour depth: two arms, one vocabulary

Every hue above is a **role**, not a colour: ten of them, spelled once in
`tui::palette` and named nowhere else in the shell. A role has two spellings,
and which one paints is the client's own `top { color … }` key — `ansi` (the
default) or `truecolor`, with `auto` deciding off `COLORTERM`. The contrast
figures are measured on a dark `#0d1117` ground, which the 24-bit arm assumes
and which is why it is opt-in.

| Role | `ansi` | `truecolor` | Contrast | Where |
|---|---|---|---|---|
| accent | `Cyan` | `#2eb8f8` | 8.41 | `▶ Busy`, a held queue cell |
| accent-dim | `Cyan` | `#298ab9` | 4.89 | `▷ Queued`, `◎ Checking`, a waiting pip |
| caution | `Yellow` | `#d29922` | 7.50 | `◌ Starting`, `■ Stopping`, a recovered `↻` |
| alarm | `Red` | `#f85149` | 5.65 | `✕ Crashed`, a failed/killed node |
| ok | `Green` | `#3fb950` | 7.45 | the header's running dot, an `Ok` node |
| idle | `Gray` | `#b1bac4` | 9.63 | `● Idle` |
| muted | `DarkGray` | `#8b949e` | 6.15 | `□ Stopped`, a receded row/cell, a free queue cell, an unavailable key hint, the quiet node statuses |
| bright | `White` | `#f0f6fc` | 17.39 | a live key cell, the selected tree label |
| selection | `Indexed(24)` | `#0d4a63` | 1.96 (as a bg) | the selected row's bar |
| inherit | `Reset` | `Reset` | — | the tree connector |

The accent moves onto the terminal's **own** blue at 24-bit: the 🔹/🔷 row icons
are self-coloured emoji already carrying `#2eb8f8`, and no palette can recolour
them — so a busy row that showed that blue in its icon column and a
terminal-defined cyan two cells later now agrees with itself.

`accent-dim` is the one role pair that **shares** a spelling with another inside
the `ansi` arm, and the reason the pre-run tier is a role at all. Its 2.49 on the
selection bar is the weakest figure in the table, beside the alarm's 2.88, and is
accepted: the hue's job is to separate the tier from `▶ Busy`, and the `▷`/`◎`
shapes and the DIM both survive the bar. The DIM **stays** in both arms —
dropping it at 24-bit would break the "two arms differ only in hue" contract
below to buy a cue the new hue already carries. The muted tier raises no such
question: it already owns its own spelling in both arms, so there is nothing in
it told apart by an attribute alone.

`inherit` is the same `Reset` in both arms on purpose. It means "the terminal's
own foreground", which is exactly what the connector was peeled off to get; a
triple there would reintroduce the tint.

The 24-bit selection bar is a deliberate small darkening of `Indexed(24)`
(`#005f87` → `#0d4a63`): every status fg it carries gains contrast on it — alarm
2.10 → 2.88, accent 3.12 → 4.29, idle 3.58 → 4.91 — while the bar still reads as
a band against the ground.

**The two arms differ only in hue.** Same glyphs, same widths, same `BOLD`/`DIM`
baseline — a depth switch is not a restyling, and a colocated differential guard
(`shell::the_two_coloured_arms_differ_only_in_hue`) renders every surface at both
depths and fails if anything but a cell's `fg`/`bg` moves. `NO_COLOR` outranks
both and is unchanged. This supersedes the old tuning note about falling back to
an `Rgb(…)` pair where a theme collapses ANSI 7/8: that is now the `truecolor`
arm, which spells idle and muted as explicit triples.

## 6. Layout / separators

The ` · ` connector, the tree gutters/guides, and right-flushed rails are used
consistently — not a 3-space gap here and a ` · ` there. The list columns are
one source (`COLUMN_ORDER`, `layout.rs`) feeding header, widths, cells **and
alignment**.

A **duration** column flushes **right** (`Column::align` — `Last Activity` and
`Next Run`) so its magnitudes stack on one screen column, exactly as the run
tree's right-flushed `TOOK` rail cell does; every other column is text (an
identity, a state word, a config label) and flushes left — including the `State`
badge composite, whose glyph must stay flush at the column's left edge. The
header row and the body cells resolve that edge through the **same**
`shell::column_alignment` call (`shell::aligned_cell`), so a future width change
can never leave a label flushed one way and its values the other. Which
formatter fills the two duration cells is §4.

The `Service` cell's **left** edge is keyed on the view. In the **flat**
overview every row is flush at the column's left edge — its status icon in the
same screen column as the `Service` header's own `S` — because flat view draws no
group headers and so reserves no column for one. In the **grouped** tree a row
carries its tree lead-in: a group header its `⊟`/`⊞` chevron, a member its
`├─`/`└─` connector after any ancestor guide columns, and an un-namespaced peer
row a blank of the chevron's width (`layout::TREE_TOP_LEVEL_INDENT`) so its icon
shares the group-icon column. One helper (`layout::top_level_lead`) resolves that
lead from the view flag, and the row and its activity peek both read it, so the
peek's `▏` bar always descends from the icon it hangs off.

The **`Queues` section** (under the last service row, ADR-0025's 2026-09-06 amendment) is the
one part of the list that does **not** ride this grid: it is its own small table, laid from
column **0**, with its own five columns and its own `COLUMN_SPACING` gutters
(`layout::QUEUE_COLUMN_ORDER` — the section's `COLUMN_ORDER`, resolving both its header line
and its lane lines):

| Column | Width | Content |
|---|---|---|
| `Queue` | the section's own lane names: the widest plus the `🧵` lead, floor 6, capped by what the width leaves | `🧵`, one space, the lane name |
| `Capacity` | the width's slack, floor 16 | the bar: `▮` per run **holding** the lane, past the declared width included, then `▯` for each unit of free capacity the width leaves, the `╎` fence, then one `∙` per waiter — each run fitted to the field, ending in ` +N` when it does not fit whole; no fence and no pips when nobody waits; a lane with neither a holder nor a declared capacity (a paused `parallelism 0`, or a width the daemon has not sent, holding nothing either way) **opens** the field with the `╎` door and stacks its pips behind it; blank only when there is no bar **and** nobody waiting |
| `Parallelism` | 11 | the lane's width; `?` when the daemon has sent none |
| `Held` | 4 | the count |
| `Waiting` | 7 | the count |

Every column flushes **left**, so each cell starts under its header's first letter — §6's rule
for a non-duration column — the three counts included, with no carve-out. Past the name column
the section costs a constant **50** cells with `Capacity` at its own floor, so a lane needs
`name + 50` columns for its row to paint whole; below that the name (and only the name) elides
with `…`. The name column reads the section's **own** lanes and **never** the list's services,
and the three counts are what no lane can move — ADR-0025's decoupling, kept where it earns its
keep.

That is because the section **stretches** too, on its own ladder (ADR-0025, as amended
2026-09-10 and again the same day): `Capacity` is the sink — everything the name column, the three
counts and the four gutters leave, floored at 16 (`layout::queue_cols`) — so the section's five
columns and four gutters sum to the list's content width exactly and its last column ends on
the terminal's right edge instead of the section stopping wherever the longest lane name did.
The three counted widths above are untouched at every width, and at and below the section's own
content floor the composed lines are the content-fit ones they replaced: the stretch only ever
*adds* cells, and it adds them between the lane name and its numbers. The list above spends its
slack on its own ladder, and the two share nothing but `COLUMN_SPACING`.

Both the header line and every lane line escape the grid whole — a `Table` cell clips to its
column — and are overpainted across the list's full content width (`shell::render_queue_rows`),
the same escape the activity peek's rail takes, one column further left. Neither spends
`top_level_lead`: both start at column 0 in the flat and the grouped view alike, so the section
is byte-identical across `v`. The header row carries `Modifier::BOLD` — the weight the list's
own column-header row takes — and no chevron and no icon: the section does not fold, and
nothing hangs off it. Exactly one **blank body row** sits above it — the section's separator,
and the only blank row the list draws — so the header reads as a new section rather than as one
more tree row; a board with lanes but no visible service row above them opens on the header
instead, with no leading blank. A lane that draws no bar — a paused one (`parallelism 0`) or one
whose width the daemon has not sent, in either case **holding nothing** — **opens** its `Capacity`
field with the `╎` door and stacks its pips behind it, with nothing inside: the door is what
keeps them from reading as bar cells under that header, and the `Waiting` count still says how many
wait. The field is blank in exactly one case — no bar **and** nobody waiting. Neither a lane
wider than the field nor a paused one with a run still in flight is one of them: the first has
its bar cut and marked, not dropped, and the second draws that run's cell and opens on the
after-bar door like any barred lane.

*Enforced by*, for the stretch,
`layout::tests::the_section_fills_the_content_width_it_is_given` (the header line
measures the width it is given, and the last column opens 7 cells from the right edge, over
long, wide-CJK and one-cell lane names),
`layout::tests::the_stretch_lands_only_on_the_capacity_column` (the four named widths, the number
fields and every gutter, across the same widths),
`layout::tests::a_lane_moves_only_the_bar_and_a_service_moves_nothing` (a lane renamed, dropped
or added moves only the `Capacity` field's x, and a service renamed past every lane name moves
nothing),
`layout::tests::the_stretch_is_purely_additive_below_its_floor` (against a verbatim copy of the
retired content-fit rule, swept over every width to 400),
`layout::tests::every_lane_cell_starts_under_its_header_in_both_views` (one `queue_compose` for
the header and the lanes, at the floor and stretched, in both views),
`shell::tests::the_queues_section_renders_its_own_table` (the painted section, filling a
110-column screen on its own ladder) and
`layout::tests::the_section_fills_a_fixed_screen_through_a_lane_handover` (a fixed 97-cell
screen, its header full width and every lane line inside it, through a one-wide lane's run,
wait, release and grant).

On a **narrow** terminal the list sheds whole columns **static configuration
first, live clocks last** — `Trigger`, then `Next Run`, then `Last Activity`
(`shell::visible_columns`) — so the columns that survive keep their full named
width instead of every `Constraint::Length` being crushed together. `Trigger`
goes first because it is the cadence the `.conf` already states, it does not
change while afkd runs, and it is the widest reserve of the three, so dropping it
buys the most width per column shed; the two that outlive it are the live signals
the dashboard is open for. Shedding any of them stays non-lossy — all three are
spelled in full on the info view (`i`). `Service` and `State` are **never**
shed: the identity and what it is doing are the irreducible core, the same rule
`treeview::tree_columns` states for the run tree rail's `ST`. The thresholds are
pure functions of the terminal width, derived from the column widths plus the
`SERVICE_COL_WANT` name budget — never content-aware, so adding a long-named
service can never drop a column, and a resize back across a threshold restores
it. The run view's pinned list-row header sheds identically (it is handed the
same set).

On a **wide** terminal the list **stretches** to fill it (ADR-0070 §6, as amended
2026-09-09): at and above the width at which the full column set first fits —
`shell::stretch_floor`, the ladder's top rung, derived from the column widths plus
`SERVICE_COL_WANT` and so never written down — the visible columns and their gutters sum
to the terminal width exactly, and the table's right edge is the screen's. The slack goes to **`Service` and `Trigger` only**: `Trigger` takes a quarter,
capped at double its named reserve, and `Service` takes the whole remainder after it.
`State`, `Last Activity` and `Next Run` keep their reserves at every width — each is
format-saturated, its widest emittable value equal to its header, so a cell added to it is
dead — and `COLUMN_SPACING` is not widened either: the gutter is shared with the `Queues`
section below, which stays on its own ladder (ADR-0025). Both stretched widths are pure functions of the
terminal width and **never** of the content, so no column moves as a service is added,
renamed, filtered or collapsed; the content-fit `Service` fold therefore governs the shed
rungs alone. Below the floor nothing changes — the un-consumed remainder still parks on
the right edge — so the narrow end is byte-identical. The `Trigger` cell elides against
its *stretched* width, so a config-sourced duration that ends in `…` at the floor renders
whole once the column has grown past it.

*Enforced by* `layout::tests::every_column_declares_its_edge` (the alignment map
itself, keyed per variant so a new column must choose an edge),
`shell::tests::the_duration_columns_flush_right_at_every_rung` (the rendered
cells, at the top rung and one cell below each of the two rungs where `Trigger`
and `Next Run` go),
`shell::tests::flat_rows_flush_to_column_zero_while_grouped_keeps_the_lead_in`
(both halves of the `Service` left edge, over one fixture at every ladder rung),
and — for the stretch —
`shell::tests::the_stretched_table_fills_the_terminal_exactly`,
`shell::tests::the_stretch_lands_only_on_service_and_trigger`,
`shell::tests::above_the_floor_the_columns_ignore_their_content`,
`shell::tests::a_wide_board_holds_every_column_x_through_add_rename_filter_collapse_and_view`,
`shell::tests::below_the_floor_no_column_stretches` and
`shell::tests::the_trigger_cell_elides_against_its_stretched_width`.

## 7. Cross-view footer / legend parity

Every footer (list / run / info) and the help overlay share one wrap
source (`legend::wrap_hints` / the shell's `hint_line`) and the same key
spellings, lowercase hint labels, and structural whitening — no per-surface
re-implementation. The combined run view (ADR-0071/ADR-0076) shows one
pane at a time and renders **one** footer for it (`treeview::split_footer`) — the shown
pane's nav hints plus a shared `Tab`/`s`/back/help/quit tail. Both frame keys name their
**destination**, never a mode word: `Tab tree` while the log is shown and `Tab log` while
the tree is, and `s node output` on the tree (the key lands you on the log). Only on the
log, where `s` toggles in place, is it the plain `s scope` — **stateless** in the footer,
because the live scope lives in the log pane's own title (`Log · <node>` when scoped to the
tree cursor's node, `Log · all` whole-service), so cursor movement re-titles the pane rather
than the footer (slice C).

**A footer that carries categories renders as a column grid.** `layout::footer` and
`treeview::split_footer` mark their category seams with a zero-width `Hint::Break` — *act on
this service · inspect it · move around the list · the daemon* on the list, *navigate the
shown pane · the frame · the daemon* on the run view, cut along the keymap scopes — and
`legend::grid_rows` runs each category **down** a short column of at most `GRID_ROWS` (3),
the columns side by side. The grouping is spatial, so it costs no words: no labels, no
rules, no box-drawing, no hue. The seam is a **4-space gutter**, against the ordinary 2
inside a category that spills into a sibling column; each cell is left-aligned, so every
column has exactly one rail and no interior padding. A **state-gated** key contributes its
column whatever the state: the cells and their order are a constant of the *arm*, and only
their weight tracks the gate (§5) — a force-abandoned `Crashed` card's four operator cells
are all there, all dim, so nothing right of them slides when the daemon moves the card — as
are the two lane cells (`+ widen`/`- narrow`) beside them, which gate on the selection
naming a `queue` rather than on its badge, and are dim on a group header, which names no
lane. A **queue-lane** row is the third selection arm: it is not a card, so it composes the
two lane verbs (`h narrow`/`l widen`, the `queues` scope) as its whole actions category and
— like the group arm — **no inspect category at all**, since `o`/`i`/`Enter` do nothing
there. Only an arm that
composes no such category at all (the no-selection arm acts on nothing) leaves the column
out. The affordance — a confirmed filter's needle, its leading ` · ` shed — is the
**header row** above the grid; a `Hint::Note` (the poison `✕` line) takes a full-width row
**under** it. No categorised footer opens with a `Bare`, so nothing else rides that row. The
gutters are constants but the **row count falls as the terminal widens** — `grid_rows` is a ladder
that takes the fewest rows fitting the width — so the grid is byte-identical **within a width
band** and steps to a shorter, wider shape at each band edge (the selected-service footer: 3
rows at 77–104 columns, 2 at 105–167, 1 from 168 — one ladder for **every** badge, since the
cells no longer move; a card wedged in `Stopping` is the single exemption, at 80/110/174,
where the `x` cell's `force-stop` spelling widens its column by 3. The group arm: 73/99/165;
the no-selection arm, which composes no actions category at all: 43/59/85; the
**queue-lane** arm, whose actions category is the two lane verbs alone and which composes no
inspect category: 51/61/97).
An operator resizing inside a band sees nothing move; a wide terminal *does* collapse the
legend to a line, and the body gets the rows back.

**Three rows of hotkeys is the ceiling.** A footer too **narrow** for its 3-row rung — or too
**short** to paint even one row of it — does not reflow to a fourth row and does not truncate
a flat wrap mid-legend. First it **sheds the dim cells** (`legend::shed_dim`) and re-grids:
the keys that cannot be pressed go before the keys that can, so a narrow terminal keeps
exactly the footer it had before the gate moved into the styling (66–76 columns on the
service arm, jitter and all). Only below that does it **hide the hotkeys**, keeping any
header row, any `✕` note, and one row holding `? help` so the way *into* the keys is never
lost. When the body floor squeezes even that, the note sheds first, then the help row; only a
header the run view still carries outranks them. The flat greedy `wrap_hints` remains the
fallback only for a footer that carries **no seam** — the info view's globals, a flash, the
filter prompt. So the card's promise — the key block does not move under the operator — holds
at ≥77 columns; narrower than that, a shed footer is a second shape and still reflows.

The list footer is **hotkeys only**, on either selection arm — a service row and a group
header alike. It names neither the selection nor its state: the row's own cells carry its
identity and its `State` a line or two above and survive every shed rung (§6), under a
background bar that says which row it is, so a second printing would only cost the line that
wraps first. That is why nothing else follows the name out of the footer either — the
`(orphan)`/`(stale)` words live in the help legend and the info view's `Config` row, and a
group op's blast radius is stated in the confirm modal's title. Every footer hint is a glued
`Bare` or a `Hint::Key`, and none is **hued**: the footer's style axes are exactly two —
whitening a live key cell, and receding an unavailable one (key **and** label) to
`DarkGray` + `DIM` (§5). Nothing else on the line carries a colour, and dynamic text
carries neither.

**A live flash owns the whole footer on all three views.** The list, the run view and the info
view each hand a live flash to one composer (`legend::flash_footer`), which replaces the
contextual footer for the flash's 4 s window and gives it back byte for byte when it expires —
so a reload verdict or a refusal posted while the operator is in a log tail or a detail page is
read there, not lost. The contextual (non-flash) footer stays hotkeys only; the flash is the
only transient line, and the status-line grammar (§1) is its wording. *Enforced by*
`shell::tests::a_flash_composes_one_footer_on_all_three_views` (parity over the whole notice
census) and `shell::tests::a_flash_paints_and_expires_on_the_run_and_info_views`.

**A toggle that has no destination to name reports its state in its own label**, as a
trailing `●` (on) / `○` (off): the run view's `f follow ●`/`f follow ○`
(`treeview::tree_nav_hints`) and the list's `b busy ●`/`b busy ○` busy lens
(`layout::footer`, all three arms). The glyph lives in the **label**, never in the key, so
only the key whitens and the drift guards on the key cells are untouched. Reach for it only
where the destination wording of §7's frame keys cannot work — a lens either hides rows or
does not, and a board it has emptied has nothing left to name — and pair it with the state
the toggle is in *now*, not the one the key would move to.

**No footer wears a cursor or a tree glyph.** Both arms open on a key, flush at column 0
(matching the title row and the `Service` header). Selection is carried by the
row's background bar — the list dropped its `> ` marker and the gutter that held it in
`9a41833` — so a `▸` on the footer marks a cursor that no longer exists, and it is a scaled
`▶`, the running-state glyph, sitting two cells from the real badge: the triangle family is
reserved for **state** (§5, `layout.rs`'s `group_row_label` note). A chevron belongs to a
row that has a subtree to toggle; the group footer arm words that state in the
`Enter/h collapse` hint beside it instead.

*Enforced by* the shared `legend` module (one `Hint` model, one `wrap_hints`, one
`grid_rows`) and the `assert_canonical_key_glyphs` call on every footer + the help legend
(dimension 2); the grid rule by `legend::tests::grid_rows_lays_the_categories_down_columns`,
`the_grid_is_byte_identical_within_a_band_and_steps_at_its_edges` and
`shell::tests::the_list_footer_paints_its_columns_on_a_real_grid`; the one-ladder-per-badge
rule by `legend::tests::every_badge_shares_one_service_band` and
`shell::tests::a_badge_change_moves_no_footer_string`, the shed rung by
`shell::tests::the_dim_cells_shed_before_the_hotkeys_hide` and the two style axes by
`shell::tests::hint_line_never_whitens_the_affordance` +
`a_dim_hint_recedes_in_both_spans`; the hotkeys-only rule by
`layout::tests::contextual_footer_opens_at_a_key_and_names_nothing` (the service arm, over
every badge and config state) and
`layout::tests::group_selected_footer_opens_at_a_key_and_names_nothing` (the group arm, which
also rejects `⊞`/`⊟`, `▸` and the tree connectors); and the no-leading-`Bare` invariant behind
it by `legend::tests::no_categorised_footer_opens_with_a_bare`, which walks every arm.

## 8. Dialogs (popups & panels)

Five bordered dialogs share one frame — the disconnected notice, the `?` help
overlay, the force-stop confirm, and the four fan-out confirms (`t`/`s`/`x`/`r`
over >1 member, one shared body). They read as one designed system:

- **Gutter — owned by `render_popup` alone** (`shell.rs`). Its
  `Padding::new(2, 2, 1, 1)` lays out two blank columns each side and **one**
  blank row inside the top and bottom border. A call site never opens or closes
  its body with a `Line::from("")` to pad it: the two stack into a double gutter
  (the bug this rule was written for). A body starts and ends on content.
- **Backdrop recede — owned by `render_popup` alone** (`shell.rs`). While a popup
  is up, `BACKDROP_RECEDE` is laid over the whole frame *before* the popup's
  `Clear`, so the dashboard behind it drops a weight step and the popup — painted
  after — is the only thing at full weight. That is what makes a modal read as
  modal and signals that input is captured. It is the `DIM` half of `recede_style`
  (§5) and **not** the helper itself: a whole-frame `set_style` cannot pick a leg
  per cell, so its `DarkGray` fg would land on the selection bar (the one place
  `recede_style` refuses it) and would flatten the status hues the operator reads
  *while* answering a confirm. Ungated by `color` — `DIM` is an attribute, not a
  colour, and `NO_COLOR` is where the popup has fewest other cues.
- **Indent.** A **listed item** — a confirm target, and the `… and N more` tail
  standing for the ones past the cap — carries `DIALOG_ITEM_INDENT` (`shell.rs`),
  applied by `dialog_item_line`, never a literal at the call site. Everything else
  is **flush** at the gutter: a note (`N skipped`), consequence prose, the hint
  legend.
- **Title casing: Sentence case**, hyphen included — `Disconnected`, `Help`,
  `Force-stop`, `Start 5 services?`. The compound verb is spelled one way in the
  title and the body (`Force-stop`, never `Force stop`). Body text is Sentence
  case prose; the hint labels stay lowercase (§1, §2). A **confirm gate asks a
  question**, and the question ends in `?` wherever it lands: the fan-out modal
  asks in its title (`Start 5 services?`) because the title is its only prompt —
  its body is a target list plus the legend; the force-stop modal keeps a plain
  `Force-stop` title and asks in its first body line (`Force-stop 2 stuck
  services?`), where the `stuck` qualifier fits. An accepted divergence: both
  arms ask, one row apart.
- **Accept label: the bare verb** — `y force` / `y run` / `y start` / `y stop` /
  `y restart`, with `n cancel` beside it. Not `<verb> all`: the scope is already
  stated by the title one row up (`Start 5 services?`) and enumerated by the list
  below, and `force all` reads wrong on the force modal's legitimate single-target
  case. The bare verb is also the list footer's vocabulary (§7).
- **Body prose: destructive-only.** Consequence sentences appear **only** where the
  action is irreversible — the force-stop modal states both what it kills and what
  it leaks, before `y`. A fan-out gate is reversible (start what you stopped), so it
  carries no prose; its list *is* its body.
- **Info-view section panels diverge on purpose.** They use `block.inner` with no
  `Padding` (0/0). They are persistent data panels sized to their own row count
  (`rows + 2`), so a gutter would cost two field rows per panel across the whole
  grid; a modal overlay pays that once and reads better for it. Recorded at the
  panel `Block` in `render_info`, and excluded from the popup gutter guard by design.

*Enforced by* `shell::tests::every_popup_owns_exactly_one_gutter_row` (all seven
popup surfaces, over an adversarial long/wide-CJK/combining-mark fixture — a call
site that re-pads either end fails), `dialog_list_items_share_one_indent`,
`dialog_titles_are_sentence_case` (via `legend::assert_sentence_case_titles`, the
Sentence-case sibling of the Title-case label guard),
`confirm_accept_labels_are_the_bare_verb`,
`a_popup_recedes_the_backdrop_and_stays_bright_itself` (all three popups × both
`color` legs, differential at the buffer: the backdrop gains `DIM` and *nothing
else*, the popup renders cell-for-cell as it does on a bare frame),
`dismissing_a_popup_restores_the_backdrop_next_paint`, and
`backdrop_recede_is_the_dim_half_of_the_house_recede`.

---

**Enforcement is grep-shaped, not a framework:** cheap `#[cfg(test)]` guards that
ride the existing suite, so drift fails `cargo test` (and CI), not the operator's
eye. When a vocabulary is shared, assert **one source** feeds every surface
rather than hand-writing the expected strings twice.
