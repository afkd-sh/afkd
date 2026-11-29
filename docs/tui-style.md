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
those echo the config vocabulary verbatim (`09:00`, `1m~3m`, a board name), the
lowercase-data exemption. The `Queue` row's value takes it too: the level in
`ops.heavy (normal)` is the config word (`low`/`normal`/`high`), not a label.
Their *labels* are not exempt: `trigger_rows` runs each config key through
`infoview::pretty_key`, so they render `Board`, `Pick from`.

The host-load strip's `CPU` / `Mem` / `Net` (ADR-0080) are **field labels** and
take Title Case like every other label on the surface. Each one *precedes* the
reading it names (`CPU ▂▃▃  38%`), which is what a label does; the header's `tok`
is a **unit**, and a unit *follows* its number (`15.8M tok`) — so `tok` stays
lowercase and the old exemption that grouped the strip with it is withdrawn.
`CPU` is uppercase throughout because it is an **initialism**, not a word: an
initialism keeps its capitals inside Title Case (`Next Run`, but `CPU Load`), the
way `PID` or `URL` would. `Mem` and `Net` are abbreviated words, so leading
capital only. `Net`'s `↓`/`↑` are data, not label.

*Enforced by* `layout::every_layout_label_set_is_title_case`, which runs the three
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
capacity set to 4`, `Queue ops paused`, `Config reloaded · 1 added, 2 changed`). A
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

Every displayed key glyph is **sourced from the effective keymap** through `keys.rs`
(`Keys::primary`/`all`/`pair`, keyed by an `act::` action const), so a rebound
keymap, such as the TUI tests build, moves the footer and help overlay with
dispatch; the chord→glyph map there is the canonical vocabulary above. Only
*composition* (the `/` joiner, the ` or ` tail, the two-space movement gap) and the
labels stay literal — and that includes a key named inside prose (`/ filter:`,
`(esc)`, `busy only (b)`), which is a key like any other. Prose that names an **event** instead
is not a key and does not track the keymap: the 🕸️ legend note reads "restarts on its
new config after this run", saying when the service takes up its new recipe rather than
which key does it — don't "fix" it into a keystroke. An **unbound** action
renders **no hint at all**: there is no glyph to print, and a footer never
advertises an unpressable key. A key that *is* bound but whose gate is closed for
the current selection is a different case — it is rendered **receded, never
dropped** (§5, §7, ADR-0026 as amended), because the glyph exists and only this instant's
state withholds it. A confirm dialog's accept hint is labeled with the **bare verb**
— see §8.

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

*Enforced by* the list header's `Runs`/`Errors`/`Elapsed` drift guard
(`shell::tests::the_list_sheds_along_the_ladder`) plus the shared render fixtures; the info view says `Failures` (`infoview.rs`) and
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
kind glyphs, the status (ST) glyphs, the `◇`/`◆`/`▫` row marks
(`layout::Mark`, resolved by `layout::card_mark`), the 📦/📜 group icons
(`layout::group_icon`) and the queue lane's `≡` lead (`layout::QUEUE_LANE_GLYPH`) —
every identity cell on the list is one of them,
a glyph and **one** space before the name — the eighths ladder `▁▂▃▄▅▆▇█`
(`layout::TREND_LADDER`) every host-load trend lane draws on, and the `!`/`*`
sigils. The strip's weight rule is the ladder's companion: below 24-bit each lane's
**newest** cell and the value it produced are the only lit runs on the row, so the
eye lands on "now" without a second hue (ADR-0080 §2); at 24-bit each lane sits on
a chip in a hue of its own instead (the load chips, below). Color means **one** thing (the badge-palette philosophy: restrained,
earned — red = broken, one accent, a grayscale ladder); a signal is not dyed two
ways. That rule reaches the glyph family too: a glyph that carries **red** in it
(🚦/🚥 for the lane lead, say) is refused however apt, because a standing red on
a healthy row reads as an alarm that never clears. Every coherence claim must
hold under `NO_COLOR` too (bold / dim / glyph carry it).

The **state vocabulary** is eight words, each with one glyph and one accent —
`◌ Starting` and `■ Stopping` yellow (transitional), `● Idle` gray, `▷ Queued`
and `◎ Checking` the **pre-run step** (spelled per depth below), `▶ Busy` bold
in the accent itself (the one accent), `□ Stopped` faint, `✕ Crashed`
red+bold. At 24-bit `● Idle` splits: its dot takes the health green and its word
the secondary gray, so a live service reads alive at a glance and stays quieter
than every badge that is doing something. Shape carries meaning inside it: circles arm, squares tear down — a
poller's beat looking at its board is still arming, so `Checking` takes the
hollow-target circle — and hollow-vs-filled is that axis one step further: `▷` is
`▶`'s hollow twin, so a
run waiting at its `queue` lane's door reads as work that exists but is not
running. What the two pre-run states are *spelled* in depends on the depth: at
`ansi` they share `Busy`'s cyan at DIM, because sixteen colours hold no second
blue to name, so there the DIM alone tells the tier apart; at `truecolor` they
take a purple of their own (`#bb9af7`) and drop the DIM, so the tier stops
resting on an attribute a terminal is free to ignore. Either way `Busy` stays
the only thing that shouts — at 24-bit by hue *and* weight.

A service's **row mark** is health × activity (`layout::card_mark`).
Trouble outranks off and executing outranks both, so a receding mark never
swallows an alarm or a live drain:

| State | Mark | 16 colours | `NO_COLOR` | 24-bit |
|---|---|---|---|---|
| parked, clean | `◇` | the accent | plain | the mark blue |
| executing, clean | `◆` | the accent | plain | the accent |
| parked and troubled (failed since its arm, or crashed) | `◇` | bold, the alarm red | bold | the alarm red |
| executing and failed | `◆` | bold, the alarm red | bold | the alarm red |
| stopped, clean | `▫` | dim, faint | dim | faint |

The marks are one set at every depth: fill carries activity, and the shell's style
(`shell::mark_style`) carries health and off. Below 24-bit the weight is the
baseline, as a badge's is, so `NO_COLOR` still tells a troubled mark from a clean
one, and the 16-colour hue, the nearest named colour of the mark's 24-bit hue,
layers on top; at 24-bit the hue alone carries it. A mark is one cell at every depth.
`◇` and `◆` are East Asian Ambiguous, under the same single-width caveat
`Badge::glyph` documents for `●`/`▶`, and so is the `≡` lane lead. A lane's held
and waiting runs draw these same two marks, so a CJK-wide terminal draws a
lane's diamonds as it draws a row's. `▫` is Neutral.

The `?` legend's two **mark notes** are one set for every depth: `◆` *Executing
now* and `◇` *Failed runs or crashed*, styled as the list styles the same marks —
at 16 colours the accent `◆` and a bold red `◇`, under `NO_COLOR` a plain `◆` and a
bold `◇`, at 24-bit the accent and the alarm red. Each note is a `Hint::Note`
carrying its `layout::Mark`, so its glyph comes from `Mark::glyph`, the choice
`card_mark` reads too, and its style from `shell::mark_style`, the list's own
mapping: a troubled `◇` in the legend reads apart from a clean one, and
restyling a mark moves the list and the legend together. The 🪦/🕸️ notes are reconcile markers, drawn at every depth, and keep
their glyph and the base tone.

The `Queues` section's `Usage` field **borrows** that vocabulary rather than
owning a palette of its own: a lane's bar pictures its members as services. A run
holding the lane is `◆`, the executing mark (`Mark::Executing`), in the accent a
`▶ Busy` lane-mate wears; a run waiting at the door is `◇`, the parked mark
(`Mark::Parked`), in the pre-run step a `▷ Queued` one wears; so a lane reads as
that many services running and that many waiting. The diamonds take the lane's
hues and not `shell::mark_style`'s, so a waiting `◇` is never a parked row's mark
blue or a troubled one's red. A free `▯` is nothing and no diamond, so it never
reads as a service, and it takes the muted recede — as does the `╎` fence
between the two runs. At 24-bit the free run takes a
darker tone of its own (`free`), the fence and the `≡` lead are faint, and a
`Held` or `Waiting` count above 0 takes its run's hue, the accent or the pre-run
purple; a zero takes the row's tone, the ground on a lane in use and faint on one
no run holds (below). On the selection bar the free run, the fence
and the lead keep the recede, since a dark tone sinks into the bar. A held `◆` is drawn once per
**holder**, the ones past the lane's declared capacity included (a narrowing never
evicts a live guard, so a draining lane holds more than it is wide), and every
one of them takes `▶ Busy`'s accent: the field gains no fourth glyph and no hue
of its own for them, and the `Capacity` count beside the bar is what tells an
over-held lane from a full wider one. Each run's own ` +N` overflow mark
rides that run's style, which is what keeps two marks in one row legible as two.
`shell::queue_lane_spans` **asks** `badge_style` for the held and waiting runs
and `recede_style` for the quiet ones, so re-hueing a badge moves the bar with it and no
`Color` decision leaves `tui::palette`. A held cell is deliberately
undifferentiated between `Busy` and `Checking` — the bar is a count, not a census
(ADR-0025). Nothing else on the line moves, and `NO_COLOR` gains no new posture:
the filled and outline diamonds and the door between them carry the distinction
on their own, with `BOLD` on held and `DIM` on the waiting run.

A footer's key cells carry two weights of their own, on the grayscale/weight
ladder and with no new hue. In a `hint_line` row, the run view's and the info
view's footer and a confirm's legend, a key the selection can take is **lit
whole**: its key and its label take the bright hue (`White` at 16 colours), and
under `NO_COLOR` both are bold at full intensity, without the footer's `DIM`, so
the pair reads as one lit cell (`shell::lit_key_style`). A key the selection
cannot take right now **recedes whole**, key and label alike, in both footers
(`shell::receded_key_style`): at 24-bit to the free tone, the darkest step that
still reads as text, with no `DIM`, so its contrast is the table's figure on any
terminal and it sits below the footer's dimmed prose; at 16 colours to the faint
tone (`DarkGray`) + `DIM`; under `NO_COLOR` to `DIM` alone, not bold. At 16
colours and under `NO_COLOR` that is the darkest step the depth reads at, so what
sets the two apart there is the lit cell. The list footer's key badges keep a
live look of their own and recede the same way (§7).

The whole `Stopped` **row** recedes to the faint tone (`shell::row_line_style`),
at its own `□ Stopped` badge's weight, so the row reads as one switched-off thing
rather than a quiet badge on a loud line, and a stale `Last Activity` or far
`Next Run` takes the same faint tone (`shell::recede_style`). At 24-bit the
receded cell and the stopped row carry no `DIM`: the faint hue alone is the
recede there, and a dimmed faint would be a darker tone than the one the night
look names. Under `NO_COLOR` the stopped row keeps its `DIM`, since a row with no
palette has nothing else to recede with.

That row recede has exactly three standing exemptions. The tree guide
(`shell::connector_style`) and the row mark keep their own look — the guide so
the group's column runs unbroken down a stack of stopped members, and the mark
because it takes its own style, a faint (and below 24-bit dim) `▫` for a clean
stopped service and the troubled `◇` for one that failed, which drops the row's
`DIM` so it reads bold, not dimmed —
and the **selected** row lifts the recede entirely, badge included: the faint
tone sinks into the selection bar and `DIM` under `REVERSED` is no better, so the
one row the operator is looking at gets legibility, and still says "off" by
shape (`□ Stopped`, the `▫` mark, the blank `Next Run`).

A **queue lane** no run holds (`Held` 0) recedes the same way (`shell::lane_line_style`,
which asks `row_line_style` for `Stopped`): its whole line is faint at 24-bit with no
`DIM`, faint plus `DIM` at 16 colours, and `DIM` alone under `NO_COLOR`, so an idle
lane stands back from a busy one as a stopped service stands back from a running one.
What carries its own look keeps it, as the stopped row's mark does: the free run's
tone, the waiting `◇` pips and a `Waiting` count above 0. The name, the zero counts,
the capacity and the gaps take the row's recede. The selected lane lifts the recede
exactly as a selected stopped row does, and a run taking the lane lights it again, at
the row's own weight. *Enforced by*
`shell::tests::a_lane_no_run_holds_recedes_as_a_stopped_row_in_every_palette` (a lane
held 0 and held 1, off the bar and on it, in all four palettes) and
`top_dims_a_queue_lane_no_run_holds_and_lights_it_while_one_does` (a live `afkd top`
at 16 colours, dim while the lane is free, lit while a run holds it).

The glyph *maps* are single functions, so a surface reads the vocabulary rather
than hand-spelling it.

A **multi-copy family**'s row adds one mark to the identity cell, plain text in the cell's
own style: ` ×N` after the name counts its live copies (`develop ×3`,
`family::COPIES_MARK`). Its `State` cell is a single service's: the most urgent badge any
copy wears and the longest time a copy has been in it (`family::fold_row`), with no count,
so the column keeps its one width. `×` (U+00D7) is East Asian Width *Ambiguous*, under the
same best-effort single-width caveat `Badge::glyph` documents for `●`/`▶`.

### Colour depth: the 16-colour arm, the night look and the day look

Every hue above is a **role**, not a colour: ten of them, spelled once in
`tui::palette` and named nowhere else in the shell. A role has three spellings,
and which one paints is picked from the terminal, once, as top starts:

1. A present, non-empty `NO_COLOR` paints no colour at all, and a terminal whose
   `COLORTERM` does not say `truecolor` or `24bit` paints `ansi`. Neither is
   asked anything.
2. A 24-bit terminal is asked for its background with OSC 11
   (`ESC ] 11 ; ? ESC \`), after raw mode is on and before the alternate screen,
   then for its device attributes with DA1 (`ESC [ c`), which every terminal
   answers, after any reply before it. Top reads until the DA1 reply, at most
   100 ms: a terminal that reports its background has done so by then, one that
   does not has said so with DA1 alone. The background reply is
   `ESC ] 11 ; rgb:R/G/B` ended by ST or BEL, each channel one to four hex digits
   (`palette::Palette::for_background`).
3. A reply whose WCAG relative luminance is above 0.5 paints the **day look**, a
   darker one the **night look** (`truecolor`). No reply, or one that does not
   parse, paints `ansi`: the 16-colour render follows the terminal's own theme,
   where a guessed ground could put pale text on white.

A reply that comes after the 100 ms, over a slow link or from a busy multiplexer,
reaches the event reader, which spells it as keys: Alt+`]`, `1`, `1`, `;`, the
body's chars and Alt+`\` or Ctrl+`g`. Top never acts on them. It knows how far
the query read (`reply::Owed`), so it recognises the rest of the reply from there,
however late, and drops it as one sequence, from its opening Alt+`]` up to its ST
or BEL; the event reader hides a late DA1 reply by itself. Nothing but that opening
is taken before a reply starts, so the user's own `Esc` always works, and a key
that does not continue the reply, or comes after it, works as usual. While the
body of a reply split across the 100 ms is still owed, a printable key reads as
part of it. Seven more roles
(`palette::Tone`) exist only at 24-bit: nothing paints them at 16 colours or under
`NO_COLOR`, where their cells keep the look they have there. The night look's
contrast figures are measured on a dark `#0d1117` ground, the day look's (below)
on white.

| Role | `ansi` | `truecolor` | Contrast | Where |
|---|---|---|---|---|
| accent | `Cyan` | `#7aa2f7` | 7.51 | `▶ Busy`, a held queue cell, the executing `◆` mark and the legend's executing note; below 24-bit the parked `◇` mark; at 24-bit a `Held` count above 0 |
| pre-run | `Cyan` | `#bb9af7` | 8.18 | `▷ Queued`, `◎ Checking`, a waiting pip; at 24-bit a `Waiting` count above 0 and the load strip's mem bars |
| caution | `Yellow` | `#e0af68` | 9.46 | `◌ Starting`, `■ Stopping`, a recovered `↻`; at 24-bit the header's cost |
| alarm | `Red` | `#f7768e` | 7.15 | `✕ Crashed`, a failed/killed node, a troubled mark and the legend's failed note; at 24-bit a faulted header down count |
| ok | `Green` | `#9ece6a` | 10.35 | the header's running dot, an `Ok` node; at 24-bit the up count, `● Idle`'s dot and the load strip's two net lanes' bars |
| secondary | `Gray` | `#a9b1d6` | 8.96 | `● Idle`; at 24-bit only its word, and every trigger that is not a plugin's |
| faint | `DarkGray` | `#565f89` | 3.06 | `□ Stopped`, the stopped `▫` mark, a receded row/cell, the quiet node statuses; below 24-bit a free queue cell and a key cell or badge the selection cannot take; at 24-bit the header's `·`, a plugin trigger's `@scope/`, a lane's `≡` lead and its fence |
| bright | `White` | `#f0f6fc` | 17.39 | a live key cell, its key and label, the selected tree label |
| selection | `Indexed(24)` | `#232a45` | 1.34 (as a bg) | the selected row's bar |
| inherit | `Reset` | `Reset` | — | the tree connector |
| text | — | `#c0caf5` | 11.72 | the ground: every cell no other role hues |
| muted | — | `#737aa2` | 4.54 | the column headers, a fresh `Last Activity`, a soon `Next Run`, the load strip's labels |
| rule | — | `#292e42` | 1.41 | the `─` rules under the load strip and above the footer, and the chip under a live key badge |
| plugin | — | `#7dcfff` | 11.03 | a plugin trigger's name after its `@scope/`, the load strip's cpu bars |
| mark | — | `#3d59a1` | 2.83 | a parked, clean service's `◇` mark (the accent below 24-bit) |
| free | — | `#3b4261` | 1.93 | a lane's free `▯` cells, a key cell or badge the selection cannot take |
| chip | — | `#1f2335` | 1.22 (as a bg) | the chip under each load lane: its bars' background, its caps |

The faint, rule, selection, mark, free and chip figures are low on purpose: they
are structure and recede, and every one of them sits below the muted step. Of them
only faint and free colour words, a recede meant to be read last. On the chip the
bars keep their contrast: cpu 9.07, net 8.51, mem 6.72.

**The day look** is the night look on a light ground: the same roles on the same
cells, the same glyphs and the same `BOLD`/`DIM`, in triples tuned on white
(`palette::day`, `palette::day_tone`):

| Role | `day` | Contrast on `#ffffff` |
|---|---|---|
| accent | `#225ec8` | 5.99 |
| pre-run | `#8440dc` | 5.60 |
| caution | `#966000` | 5.29 |
| alarm | `#c4234f` | 5.67 |
| ok | `#3d7a28` | 5.23 |
| secondary | `#4e567e` | 7.10 |
| faint | `#7c83a8` | 3.70 |
| bright | `#1a1b26` | 17.09 |
| selection | `#dee8fc` | 1.23 (as a bg) |
| inherit | `Reset` | — |
| text | `#343b58` | 10.98 |
| muted | `#68709a` | 4.80 |
| rule | `#d0d5e3` | 1.47 |
| plugin | `#007197` | 5.51 |
| mark | `#92a6d5` | 2.43 |
| free | `#a8aecb` | 2.19 |
| chip | `#e4e6f0` | 1.24 (as a bg) |

Every role that colours text reads at 4.5:1 or better on white, and the accent
4.87 on the `#dee8fc` bar. The low set is the night's own: faint, rule, mark and
free recede below 4.5, and selection and chip are grounds, not text. One rule is
the day's alone: a **bold cell in the text tone** — the ground's, such as the
header's name and the selected row's name, or one set to it, such as a live
footer key — wears `bright` instead (`palette::paint_ground`), since on a light
ground the darkest step carries a bold cell's weight. At night bold text stays
the text tone.

**The 24-bit arm is the night look**, and the day look in its own triples. It
spells afkd's own palette from the ground up rather than recolouring the
16-colour board:

- **The ground.** Every cell no role hued (`Color::Reset`, the `inherit` connector
  included) takes the text tone, laid over the finished frame by
  `palette::paint_ground`, so the board reads one tone on any terminal theme.
- **The hues** in the table, and the badges that drop their `DIM` (`▷ Queued`,
  `◎ Checking`, `□ Stopped`), with the stopped row and an unselected receded cell
  (a stale `Last Activity`, a far `Next Run`, a peek line) and the queue runs: the
  hue alone carries the step there.
- **The row marks**: the parked `◇` in the mark blue rather than the accent, and the
  marks without the weight they carry below 24-bit, the hue alone (above), with the
  `?` legend's two mark notes.
- **The header**: the `●` and the up count in the ok green, the down count bold in
  the alarm red only when a service it counts has crashed or carries the troubled
  mark, and faint, as a stopped row recedes, when every one was stopped cleanly or
  none is down — spelled `· 0 down` at 24-bit, where it is omitted at 16 colours —
  the cost in the caution amber, every `·` faint.
- **The column headers**, the list's and the `Queues` section's, muted and **not**
  bold; a fresh `Last Activity` and a soon `Next Run` muted, a stale or far one
  faint.
- **A plugin trigger** (`@afkd/linear.issue`) in two tones, its `@scope/` faint and
  its name in the plugin blue; every other trigger secondary. A stopped row's
  trigger and times keep the row's recede.
- **Two rules** (§6), in the rule tone.
- **The `Queues` runs and counts**: the free run dark, the lead and the fence
  faint, a `Held` or `Waiting` count above 0 in its run's hue.
- **The load chips.** Each of the strip's four lanes sits on a chip: a `U+E0B6`
  cap in the chip colour, the bars on a chip background, a `U+E0B4` cap in the
  chip colour, then the value in the text tone. The bars are the plugin blue for
  cpu, the pre-run purple for mem and the ok green for both net lanes, every cell
  at full weight, since the hue is the stated colour and the value beside it
  already marks "now"; a lane's blank head is chip too. The labels (`CPU`, `Mem`,
  `Net ↓`, `↑`) are muted, the ` · ` separators keep their `DIM`, and the scales
  do not move (cpu and mem against their totals). The planner counts the caps,
  two cells a lane, so at 24-bit the trend rung sheds eight columns earlier than
  at 16 colours; the shed rungs draw no lane and so no chip, and shed where they
  always have. The caps are Powerline extra glyphs, and not every terminal draws
  them: kitty, ghostty, WezTerm and Windows Terminal draw them themselves, but
  iTerm2 only with its "Draw Powerline Glyphs" option, which is off by default,
  and the macOS Terminal not at all, and no font macOS ships carries them. So
  the client **checks**, once at start (`palette::draws_round_caps`): the caps
  are round only where the environment names a terminal that draws them
  (`TERM` `xterm-kitty` or `xterm-ghostty`, `TERM_PROGRAM` `ghostty` or
  `WezTerm`, a non-empty `WT_SESSION`), and everywhere else, tmux and a WezTerm
  reached over ssh included, a chip end is one blank cell on the chip, a square
  end of the same width. Square chips everywhere would have thrown the look away
  on the four terminals that draw it; the check never shows a missing glyph.
- **The footer's key badges** (§7): each key bold in the text tone on the rule
  tone, between two caps in that tone, the label muted. The caps follow the load
  chips' check, a blank cell on the rule tone where the terminal may lack them.

On the selection bar a receded cell keeps the 16-colour rule — the row's own fg
with `DIM` and without `BOLD` — since the faint tone (2.28 on the bar) sinks into
it, and a fresh time cell keeps the row's look, so it never reads fainter than a
stale one beside it. Every status fg stays legible on the `#232a45` bar: alarm
5.33, accent 5.60, pre-run 6.10, secondary 6.68.

What **never** moves at 16 colours and under `NO_COLOR`: the glyphs (the marks and
the `≡` lead are the 24-bit board's), the widths, every
`BOLD`/`DIM`, the blank
row under the strip, the strip itself (the bars alone, no chip, whatever the
terminal), the omitted `0 down` and the unhued header, triggers, times and queue
counts. `NO_COLOR` outranks every arm and is
unchanged. *Enforced by* `shell::tests::the_night_board_paints_every_role` (every
role above, cell by cell, on one adversarial board),
`shell::tests::the_night_header_reds_a_down_count_only_when_a_down_service_faulted`
(the down count faint for cleanly stopped services, red for a crashed or a troubled
one),
`palette::tests::every_role_spells_its_contract_colour_on_every_arm` (every role's
`ansi`, night and day triple), `palette::tests::the_day_text_roles_read_on_white`
(the day contrast claims and the low set),
`palette::tests::the_background_reply_picks_day_night_or_16_colours` (a white, a
black, a BEL-ended black, a garbled and no reply, and the grammar's edges),
`palette::tests::only_a_24_bit_request_asks_the_terminal`,
`shell::tests::query_background_reads_a_split_reply_and_leaves_what_follows`,
`shell::tests::query_background_returns_on_device_attributes_alone` and
`shell::tests::query_background_gives_up_on_a_silent_terminal` (the query's bytes,
its stop at the DA1 reply and its 100 ms bound),
`shell::tests::a_reply_split_across_the_wait_never_reaches_the_keymap` and the
`reply::tests` (a late reply's keys dropped, the keys around it kept),
`shell::tests::the_day_board_wears_the_night_roles_in_its_own_triples` (every
surface at day is the night surface cell for cell, role for role, bar the bold
rule), `palette::tests::the_ground_fills_only_unhued_cells_at_night` (the ground
and the bold rule at each depth),
`shell::tests::the_16_colour_and_plain_boards_draw_the_text_marks_without_the_night_cues`
(the same board at `ansi` and under `NO_COLOR`: the text marks in their 16-colour
hues and weights, no rule, no `0 down`, bold headers, the `≡` lead, no 24-bit colour),
`layout::tests::a_lane_leads_with_its_one_cell_glyph_at_every_depth` (the section's text
byte-identical at every depth),
`shell::tests::every_24_bit_role_reaches_a_cell`
(every surface at 24-bit, so no role is a spelling nothing paints),
`layout::tests::the_marks_measure_one_cell`,
`shell::tests::the_legend_explains_the_marks_in_the_list_looks` (the legend's
mark notes against the list's own cells at every depth),
`help::tests::every_legend_reads_its_golden` (each legend's text, one for every depth),
`shell::tests::the_night_strip_draws_each_lane_on_a_rounded_chip` (the chip,
caps and hues cell by cell, and the square ends),
`shell::tests::the_list_footer_draws_five_badges_on_each_palette` (the badges cell
by cell on each palette, round and square),
`layout::tests::the_chips_add_two_cells_a_lane_and_nothing_else` and
`layout::tests::the_strip_sheds_the_trends_as_a_group_then_net_then_mem_and_never_overruns`
(the rungs still fit with the caps), `palette::tests::draws_round_caps_names_the_terminals_that_draw_them`,
`shell::tests::no_color_flattens_every_requested_palette` and
`e2e_top::top_paints_busy_in_the_brand_blue_under_truecolor`,
`e2e_top::top_wears_the_day_palette_on_a_light_terminal` (a white, a black and a
terminal without OSC 11, each asked once before the alternate screen),
`e2e_top::top_drops_a_background_reply_that_comes_late` (a reply held past the
wait, whole or split, restarts nothing and moves nothing),
`e2e_top::top_paints_ansi_without_a_truecolor_terminal_and_nothing_under_no_color`
(neither is asked),
`e2e_top::top_draws_the_load_graphs_on_chips_under_truecolor` and
`e2e_top::top_draws_the_footer_as_five_key_badges` (the real binary).

`pre-run` is the one role that **shares** a spelling with another inside the
`ansi` arm, and the reason the pre-run tier is a role at all. Sixteen colours
hold no second blue, so there the tier keeps `accent`'s `Cyan` and the DIM
baseline carries the whole distinction; at 24-bit it is a purple of its own,
`#bb9af7` at night and `#8440dc` by day, so a queued or checking service and a busy one differ by hue, not by
an attribute a terminal is free to ignore, and the DIM goes.

`inherit` is the same `Reset` in every arm on purpose. It means "the terminal's
own foreground", which is exactly what the connector was peeled off to get; a
triple there would reintroduce the tint. At 24-bit the ground then paints it as
text, like every other unhued cell, so the connector and the name it leads stay
one tone.

## 6. Layout / separators

The ` · ` connector, the tree gutters/guides, and right-flushed rails are used
consistently — not a 3-space gap here and a ` · ` there. The list columns are
one source (`COLUMN_ORDER`, `layout.rs`) feeding header, widths, cells **and
alignment**. The column-header row is bold below 24-bit; at 24-bit it is muted
and not bold, so the rows under it carry the eye (§5).

The list's pinned title band is three rows: the title, the host-load strip and
one blank row. At 24-bit that blank row is a `─` rule, and a second `─` rule
takes one row between the table and the footer, both the full content width in
the rule tone; the footer is capped one row shorter for it, so the table keeps
its body floor. The run view and the info view draw no rules. Below 24-bit the
row stays blank and nothing sits above the footer.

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
overview every row is flush at the column's left edge — its mark in the
same screen column as the `Service` header's own `S` — because flat view draws no
group headers and so reserves no column for one. In the **grouped** tree a row
carries its tree lead-in: a group header its `⊟`/`⊞` chevron, a member its
`├─`/`└─` connector after any ancestor guide columns, and an un-namespaced peer
row a blank of the chevron's width (`layout::TREE_TOP_LEVEL_INDENT`) so its mark
shares the group-icon column. One helper (`layout::top_level_lead`) resolves that
lead from the view flag, and the row and its activity peek both read it, so the
peek's `▏` bar always descends from the mark it hangs off. A mark is one cell at every
depth (§5), so the `▏` hangs straight under it.

The **`Queues` section** (under the last service row, ADR-0025's 2026-09-06 amendment) is the
one part of the list that does **not** ride this grid: it is its own small table, laid from
column **0**, with its own five columns and its own `COLUMN_SPACING` gutters
(`layout::QUEUE_COLUMN_ORDER` — the section's `COLUMN_ORDER`, resolving both its header line
and its lane lines):

| Column | Width | Content |
|---|---|---|
| `Queue` | the section's own lane names: the widest plus the lead and its space (2 cells behind `≡`), floor 6, capped by what the width leaves | `≡`, one space, the lane name |
| `Usage` | the width's slack, floor 16 | the bar: `◆` per run **holding** the lane, past the declared capacity included, then `▯` for each unit of free capacity the lane leaves, the `╎` fence, then one `◇` per waiter — each run fitted to the field, ending in ` +N` when it does not fit whole; no fence and no pips when nobody waits; a lane with neither a holder nor a declared capacity (a paused `capacity 0` holding nothing) **opens** the field with the `╎` door and stacks its pips behind it; blank only when there is no bar **and** nobody waiting |
| `Capacity` | 8 | the lane's capacity, `0` for a paused lane |
| `Held` | 4 | the count |
| `Waiting` | 7 | the count |

Every column flushes **left**, so each cell starts under its header's first letter — §6's rule
for a non-duration column — the three counts included, with no carve-out. Past the name column
the section costs a constant **47** cells with `Usage` at its own floor, so a lane needs
`name + 47` columns for its row to paint whole; below that the name (and only the name) elides
with `…`. The name column reads the section's **own** lanes and **never** the list's services,
and the three counts are what no lane can move — ADR-0025's decoupling, kept where it earns its
keep.

That is because the section **stretches** too, on its own ladder (ADR-0025, as amended
2026-09-10 and again the same day): `Usage` is the sink — everything the name column, the three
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
is byte-identical across `v`. The header row carries the list's own column-header style
(`shell::column_header_style`) — `Modifier::BOLD` below 24-bit, the muted tone without the
weight at 24-bit — and no chevron and no icon: the section does not fold, and
nothing hangs off it. Exactly one **blank body row** sits above it — the section's separator,
and the only blank row the list draws — so the header reads as a new section rather than as one
more tree row; a board with lanes but no visible service row above them opens on the header
instead, with no leading blank. A lane that draws no bar — a paused one (`capacity 0`)
**holding nothing** — **opens** its `Usage` field with the `╎` door and stacks its pips behind
it, with nothing inside: the door is what keeps them from reading as bar cells under that
header, and the `Waiting` count still says how many wait. The field is blank in exactly one
case — no bar **and** nobody waiting. Neither a lane wider than the field nor a paused one with
a run still in flight is one of them: the first has its bar cut and marked, not dropped, and the
second draws that run's cell and opens on the after-bar door like any barred lane.

*Enforced by*, for the stretch,
`layout::tests::the_section_fills_the_content_width_it_is_given` (the header line
measures the width it is given, and the last column opens 7 cells from the right edge, over
long, wide-CJK and one-cell lane names),
`layout::tests::the_stretch_lands_only_on_the_usage_column` (the four named widths, the number
fields and every gutter, across the same widths),
`layout::tests::a_lane_moves_only_the_bar_and_a_service_moves_nothing` (a lane renamed, dropped
or added moves only the `Usage` field's x, and a service renamed past every lane name moves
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
whole once the column has grown past it. The `Service` cell elides the same way, against the
column's render width: only the displayed name is cut, with `…`, while the connector, chevron,
mark or group icon, orphan or stale marker and a family's `×N` stay whole, and a name that fits
renders unchanged.

*Enforced by* `layout::tests::every_column_declares_its_edge` (the alignment map
itself, keyed per variant so a new column must choose an edge),
`shell::tests::the_duration_columns_flush_right_at_every_rung` (the rendered
cells, at the top rung and one cell below each of the two rungs where `Trigger`
and `Next Run` go),
`shell::tests::flat_rows_flush_to_column_zero_while_grouped_keeps_the_lead_in`
(both halves of the `Service` left edge, over one fixture at every ladder rung),
and — for the stretch —
`shell::tests::the_column_widths_fit_then_fill_the_terminal`,
`shell::tests::a_wide_board_holds_every_column_x_through_add_rename_filter_collapse_and_view`
and `shell::tests::the_trigger_cell_elides_against_its_stretched_width`; for the
`Service` cell's elision,
`shell::tests::a_long_name_elides_in_its_column_keeping_its_lead_and_count` and
`shell::tests::fit_service_cell_cuts_only_the_name_and_never_outgrows_its_width`.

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

**The list footer is five keys.** `layout::footer` composes the same five on every
selection, in one order: `t run now`, `o output`, `Enter peek`, `x stop`, `? help` — the keys
reached for most. Every other key the dashboard listens for is in the `?` overlay, which lists
them all; the footer is not the keyboard. A key the selection cannot take is **receded, never
dropped** (§5), so the footer has one shape whatever is selected and nothing slides as the
cursor or the daemon moves the card:

- `t` is live when a selected copy is `Idle`, and `x` when one is still live, as dispatch
  gates them. `x` reads `force-stop` once a copy is wedged in `Stopping`, since the press then
  can only force.
- `o` is live on a service row; the run view opens on a service, so a group header, a lane
  row and an empty board dim it.
- `Enter` peeks on a service row and toggles a group on a header, where it reads
  `Enter expand` or `Enter collapse` after the fold — the same label flip as `x`'s. A lane
  row and an empty board dim it.
- `? help` is always live. A drain refuses none of the five.

On a group header `t` and `x` fold their gates over the members, live when any member can
take the key. A queue-lane row is not a card, so all four keys that act on one are dim there;
its `h`/`l` lane verbs are in the overlay.

**Each footer key is a badge.** A badge is the key between two ends, a space, then its label,
and three spaces part one badge from the next on every palette (`legend::BADGE_GAP`):

- At 24-bit the key is bold in the text tone on the rule tone (`#292e42`), between a `U+E0B6`
  and a `U+E0B4` cap in that tone, and the label is muted (`#737aa2`). The caps are the load
  chips' glyphs and follow the chips' check (`palette::draws_round_caps`, §5): where the
  terminal may lack them, each end is one blank cell on the rule tone, the same width.
- At 16 colours the key and a blank cell either side are one reversed block, bold, with no
  caps, and the label keeps the footer's `DIM`.
- Under `NO_COLOR` a badge is the key and its label, the key bold and the label in the
  plain ground, neither dim.

A key the selection cannot take recedes whole, its ends, its key and its label in the receded
key style (§5): at 24-bit with no chip, its ends blank cells and its key and label in the free
tone (`#3b4261`); at 16 colours with no reversed block, all of it `DarkGray` + `DIM`; under
`NO_COLOR` key and label `DIM`. Every width stays, so nothing in the footer slides: at 16
colours and under `NO_COLOR` the row's text is the same in every state, and at 24-bit with
round caps a receded badge draws its two caps as blank cells. `layout::badge_ends` picks the
ends from the depth and the cap check, as `layout::load_chips` does, and `shell::badge_line`
paints them. A text fence cannot show reverse video, so the manual draws the 16-colour footer
as its text, each badge's blank ends included:
` t  run now    o  output    Enter  peek    x  stop    ?  help`.

**A narrow terminal drops keys from the right.** While the badges are wider than the terminal,
the rightmost key that is not `? help` goes (`legend::fit_badges`): `x`, then `Enter`, then
`o`, then `t`. So `? help`, the way into every key, goes last of all; alone on a terminal too
narrow even for it, it stays and clips. With ends, the five fit from 61 columns, four from 50,
three from 35 and two from 22. Under `NO_COLOR` each badge is two cells narrower: 51, 42, 29
and 18.

**A lens that hides rows says so above the badges.** A confirmed filter and the busy lens each
name themselves as their state and the key that clears it, lowercased and in parentheses,
joined by ` · ` on a row of their own above the badges: `/dép (esc)`, `busy only (b)`, or
both as `/dép (esc) · busy only (b)` (`layout::lens_affordance`). The row is prose in the
footer's `DIM` on every palette, never a key cell, so it does not compete with the keys for
width or move the drop point. On a board a lens has emptied it is the one thing naming the
key that undoes it, so on a terminal so short the footer gets one row, it takes that row
over the badges. An unbound clear key drops its parenthetical.

**The run view's footer renders as a column grid.** `treeview::split_footer` marks its
category seams with a zero-width `Hint::Break` — *navigate the shown pane · the frame · the
daemon*, cut along the keymap scopes — and `legend::grid_rows` runs each category **down** a
short column of at most `GRID_ROWS` (3), the columns side by side. The grouping is spatial,
so it costs no words: no labels, no rules, no box-drawing, no hue. The seam is a **4-space
gutter**, against the ordinary 2 inside a category that spills into a sibling column; each
cell is left-aligned, so every column has exactly one rail and no interior padding. A
categorised footer is keys and seams alone: a `Bare` or a `Hint::Note` would be laid down a
column as one more cell. The gutters are constants but the **row count falls as the terminal
widens** — `grid_rows` is a ladder that takes the fewest rows fitting the width — so the grid
is byte-identical **within a width band** and steps to a shorter, wider shape at each band
edge (the log pane: 3 rows at 55–77 columns, 2 at 78–123, 1 from 124; the tree pane, whose
nav cells and `s node output` are wider: 68/84/129). An operator resizing inside a band sees
nothing move; a wide terminal *does* collapse the legend to a line, and the body gets the rows
back.

**Three rows of hotkeys is the ceiling.** A footer too **narrow** for its 3-row rung — or too
**short** to paint even one row of it — does not reflow to a fourth row and does not truncate
a flat wrap mid-legend: it **hides the hotkeys**, keeping one row holding `? help` so the way
*into* the keys is never lost. The flat greedy `wrap_hints` is the path for a footer that
carries **no seam** — the info view's globals, a flash, the filter prompt.

Every footer is **hotkeys only**: the list's names neither the selection nor its state. The
row's own cells carry its identity and its `State` a line or two above and survive every shed
rung (§6), under a background bar that says which row it is, so a second printing would only
cost the line that wraps first. That is why nothing else follows the name out of the footer
either — the `(orphan)`/`(stale)` words live in the help legend and the info view's `Config`
row, a force-abandoned crash's recovery lives in the info view's `Recovery` row, and a group
op's blast radius is stated in the confirm modal's title. Every footer hint is a glued `Bare`
or a `Hint::Key`. On a footer `shell::hint_line` paints, none is **hued**: its style axes are
exactly two — lighting a live key cell, key **and** label, and receding an unavailable one,
key **and** label (§5). Nothing else on the line carries a colour, and dynamic text carries
neither. The list's badges are the one footer that wears a
look of its own, above. The help overlay's two mark notes are the one styled note, at every
depth: a note that explains a row mark paints its glyph in that mark's style (§5), its hue and,
below 24-bit, its weight. The 🪦/🕸️ notes stay in the base tone. One painter rule,
`shell::note_glyph_style`, serves `hint_line` and the overlay alike, so a `Hint::Note` paints
the same wherever it lands.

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
(`treeview::tree_nav_hints`). The glyph lives in the **label**, never in the key, so only the
key whitens and the drift guards on the key cells are untouched. Reach for it only where the
destination wording of §7's frame keys cannot work, and pair it with the state the toggle is
in *now*, not the one the key would move to. A list lens is not a footer key, so its state
rides the lens affordance instead (`busy only (b)`, above).

**No footer wears a cursor or a tree glyph.** Every selection opens on a key, flush at column 0
(matching the title row and the `Service` header). Selection is carried by the
row's background bar — the list dropped its `> ` marker and the gutter that held it in
`9a41833` — so a `▸` on the footer marks a cursor that no longer exists, and it is a scaled
`▶`, the running-state glyph, sitting two cells from the real badge: the triangle family is
reserved for **state** (§5, `layout.rs`'s `group_row_label` note). A chevron belongs to a
row that has a subtree to toggle; on a group header the footer words that state in the
`Enter collapse` hint instead.

*Enforced by* the shared `legend` module (one `Hint` model, one `wrap_hints`, one
`grid_rows`) and the `assert_canonical_key_glyphs` call on every footer + the help legend
(dimension 2); the five keys and their gates by
`layout::tests::the_service_footer_lives_exactly_the_keys_its_state_can_take`,
`layout::tests::the_group_footer_folds_its_members_gates`,
`layout::tests::a_lane_row_dims_every_key_but_help`,
`layout::tests::an_empty_visible_set_carries_no_selection_and_a_plain_footer` and, against the
real dispatch, `top::tests::the_footer_weight_matches_the_dispatch_gate`; the footer ↔ overlay
parity by `layout::tests::the_footer_keys_are_the_legends_keys` and
`help::tests::the_list_legend_names_every_overview_queue_and_global_action`; the lens
affordance by `layout::tests::the_lens_affordance_names_each_lens_on` and
`shell::tests::the_lens_affordance_rides_a_row_above_the_badges`; the badges by
`shell::tests::the_list_footer_draws_five_badges_on_each_palette` and
`e2e_top::top_draws_the_footer_as_five_key_badges`, and the receded badge by
`e2e_top::top_recedes_a_dead_badge_whole_and_lights_a_run_view_label`; the drop order by
`legend::tests::fit_badges_drops_from_the_right_and_keeps_help_last` and
`shell::tests::a_narrow_terminal_drops_badges_and_keeps_help`; the one shape per card state
by `shell::tests::a_badge_change_moves_no_footer_string`; the grid rule by
`legend::tests::grid_rows_lays_the_categories_down_columns` and
`the_grid_is_byte_identical_within_a_band_and_steps_at_its_edges`; the ceiling by
`shell::tests::footer_rows_walks_the_ladder_then_hides` and
`legend::tests::hidden_rows_keeps_only_the_help_key`; the two style axes by
`shell::tests::hint_line_paints_two_axes` and
`shell::tests::a_footer_row_lights_and_recedes_whole_cells_on_every_palette`; the hotkeys-only
rule by
`layout::tests::contextual_footer_opens_at_a_key_and_names_nothing` (a service row, over
every badge and config state) and
`layout::tests::group_selected_footer_opens_at_a_key_and_names_nothing` (a group header,
which also rejects `⊞`/`⊟`, `▸` and the tree connectors); and the keys-only grid by
`legend::tests::no_categorised_footer_carries_a_bare`, which walks every categorised footer.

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
  per cell, so its faint fg would land on the selection bar (the one place
  `recede_style` refuses it) and would flatten the status hues the operator reads
  *while* answering a confirm. Ungated by the colour depth — `DIM` is an attribute, not a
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
colour depths, differential at the buffer: the backdrop gains `DIM` and *nothing
else*, the popup renders cell-for-cell as it does on a bare frame),
and `dismissing_a_popup_restores_the_backdrop_next_paint`.

---

**Enforcement is grep-shaped, not a framework:** cheap `#[cfg(test)]` guards that
ride the existing suite, so drift fails `cargo test` (and CI), not the operator's
eye. When a vocabulary is shared, assert **one source** feeds every surface
rather than hand-writing the expected strings twice.
