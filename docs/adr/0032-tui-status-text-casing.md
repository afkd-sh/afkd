# ADR-0032 — TUI status-text casing: capitalize status state words

Status: accepted. 2026-06-27; amended 2026-07-16 (§Amendment: overlay-dialog key hints),
2026-09-10 (§Amendment: the host-load strip's segment labels).
Settles the casing of user-facing **status** text in the
TUI: a status *state word* leads with a capital, because it is a named status **value**,
exactly like the Title-Case column labels. Connector prose, keybinding hints, the brand
`afkd`, and the `stale`/`orphan` config-state tags stay lowercase. Confined to the
`afkd-tui` crate (a pure display change — no glyph, width, colour, or gating change).

**Builds on** [ADR-0025](0025-tui-list-view.md) (the list view, whose `COLUMN_HEADERS`
are Title Case) and [ADR-0030](0030-tui-info-view.md) (the info view, whose field labels
are Title Case). The casing here aligns the status *values* with those labels.

**See also** [`docs/tui-style.md`](../tui-style.md) — the one-page TUI style contract, of
which casing (this ADR) is one dimension; it links back here for the casing detail rather
than restating it, and colocates the enforcement pointer (`assert_title_case_labels`).

## Context

The TUI had already Title-Cased every *label* — the `COLUMN_HEADERS`
(`State`/`Service`/…) and the info-view field labels — but the status *state words* were
lowercase: the `Badge::label` vocabulary (`starting`/`idle`/`busy`/`stopping`/`stopped`/
`crashed`/`exiting`) and the header/footer run-state words (`running`/`stopped`/
`quitting`). This split — Title-Case labels beside lowercase status values on the same
surfaces — read as broken rather than deliberate.

The casing convention was recorded **only in code comments** (the `Badge::label` doc and
the `COLUMN_HEADERS`/header comments) as "Option A — lowercase house style": every label,
header, and footer token lowercase. No ADR's Decision text ever held the casing rule —
ADR-0024/0025/0026/0030 were cited by those comments only as the visual frame, not as the
casing decision. So there is no prior ADR to mark `Superseded`; this ADR supersedes a
convention that lived in comments alone.

## Decision

**Capitalize user-facing status state words (leading capital).** Every status word is a
single token, so leading-capital is Title Case here, unambiguously.

- **State vocabulary** (`Badge::label`) becomes `Starting`/`Idle`/`Busy`/`Stopping`/
  `Stopped`/`Crashed`/`Exiting`. This single definition feeds the list `state` cell, the
  contextual footer's state value, and the info/log view titles, so capitalizing it lands
  uniformly on every surface that reads a label.
- **Header/footer run-state words** become `Running`/`Stopped`/`Quitting`.

What stays **lowercase** (deliberately, not an oversight) — none of these is a status
*value*:

- Descriptive/connector prose in the header & footer sentences: `draining`, `in-flight`,
  `service`/`services`, `up`.
- Keybinding hint words in the footer (`start`, `stop`, `restart`, `reload`, `log`,
  `info`, `find`, `help`, `quit`) and the `q again to force-kill` clause.
- The brand `afkd`, service names, and the ADR-0028 reconcile annotations `stale`/`orphan`
  (additive config-state tags beside the state cell, not the lifecycle status badge).

Rationale: a status state word functions as a named status *value*, so it follows the same
Title-Case rule as the column labels and field labels; true connector prose and data
values remain lowercase. This ends the label/status split that was the visible
inconsistency while keeping the calm tone for surrounding prose. Mid-sentence capitals
(`· Busy`, `● Running · 2 service(s)`) are intentional: the state word is a value, not
prose.

The opposite resolution — keep everything lowercase with a stronger justification — was
considered and rejected: it preserves the very label/status split the change set out to
fix.

## Consequences

- One source of truth per surface stays intact: `Badge::label` (state vocabulary) and the
  four run-state literals in `layout.rs` are the only sites touched; every other status
  surface reads through `label`.
- The casing convention is now a first-class ADR, not a code comment; the comments point
  here.
- Width is unchanged — the `state` column is still sized to the widest word
  (`Stopping`/`Starting`); casing does not alter token length.
- Per-surface regression tests pin the casing on each status surface (list cell, header,
  contextual footer, info title, log title), and the lowercase `draining N in-flight`
  header clause is pinned to guard against the recase bleeding into connector prose.

## Amendment — 2026-07-16: overlay-dialog key-hint convention

The original Decision folded *keybinding hint words* into the lowercase bucket (§Decision,
"Keybinding hint words in the footer … stay lowercase"). That rule is now **split by
surface**: it holds for the always-on **footer strip** (a dense status line) but is
**reversed for the modal overlays** — the `?` help legend and the popup dialogs (the
disconnected notice), which read as laid-out dialogs, not status text.

Inside those overlays, key hints follow the idiomatic (greenfield) convention:

- **Named keys** are spelled out and Title-cased: `Enter`, `Space`, `Esc`, `PgUp`, `PgDn`
  (no `spc`).
- **`Ctrl+<X>` chords** uppercase the letter: `Ctrl+R`, `Ctrl+U/D`. Uppercase is right even
  though the keysym is lowercase — a Ctrl chord is case-insensitive, so we show the keycap.
- **Bare single keys stay lowercase** literals (`s x q o i f t r /`), where case *is*
  semantic. Semantic capitals are kept (`g/G`, `E/C`).
- **Arrows are glyphs**, vim key first and arrow second, consistently (`k/↑  j/↓`).
- **Action labels are sentence-cased** (`Move selection`, `Reload config`, `First / last`).

The always-on footer strip keeps the lowercase house style for its **action labels**
(`reload`, `quit`, `back`) — it is a status strip, not a dialog. **Amended:** its
named/modifier **key glyphs** now share the overlays' canonical Title-case convention
(`Ctrl+R reload`, `Enter/l expand`, `o/Esc back`, `Ctrl+U/D ½page`, `PgUp/PgDn page`), so a
key is spelled identically wherever it appears — the earlier footer-vs-overlay glyph
divergence was resolved rather than left standing. Only the *glyphs* moved; footer labels
stay terse lowercase, and the compact filter affordance's connector prose (`· /needle
(esc)`, a `Bare` hint, not a key) stays lowercase as before.

## Amendment — 2026-09-10: the host-load strip's segment labels

The host-load strip (ADR-0080) drew `cpu` / `mem` / `net ↓`, the last all-lowercase labels
on the board, under an exemption in `docs/tui-style.md` that called them **unit words
riding a measurement**, like the header's `tok`. That reasoning does not hold and the
exemption is **withdrawn**: a unit *follows* its number (`15.8M tok`), while each of these
three *precedes* the reading it names (`cpu ▃▃▄  38%`) and names the thing being measured —
which is what a field label does. The unit in that segment is `%`, already on the row.

The three are therefore labels under this ADR and take Title Case: **`CPU`**, **`Mem`**,
**`Net`**. `CPU` keeps its capitals throughout because it is an **initialism**, not a word —
an initialism stays uppercase inside a Title-Case label (`Next Run`, but `CPU Load`), the
way `PID` or `URL` would; `Cpu` would be the one Title-Cased initialism on the surface, and
appears nowhere else in the tree. `Mem` and `Net` are abbreviated words, so leading capital
only, and `Net`'s `↓`/`↑` are data rather than label. `tok` itself is untouched: it really is
a unit, and stays lowercase.

Nothing else on the row moves — the labels are drawn at the same widths (4/4/5 cells), so
the trend rung's fixed text, the four lane widths and every shed boundary are unchanged. The
labels now live in three named constants (`layout::LOAD_CPU_LABEL` / `LOAD_MEM_LABEL` /
`LOAD_NET_LABEL`) that the paint sites and the tests share, guarded by
`layout::every_layout_label_set_is_title_case`, which runs them through
`legend::assert_title_case_labels` and pins their drawn widths. The sampler is unaffected:
`hostload::parse_cpu` matches `/proc/stat`'s own lowercase `cpu` line, which is data, not a
label.
