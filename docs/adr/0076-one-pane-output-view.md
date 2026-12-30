# ADR-0076 — One full-screen pane in the output view: `o` lands on the log, `Tab` swaps, zoom is retired

Status: accepted, 2026-08-21. The `afkd top` per-service run view (`o`) no longer
renders a permanent 50/50 split. It shows **exactly one pane**, full-screen, under
the pinned list-row header: the flat **log** on entry, the collapsible run **tree**
after `Tab`, and `Tab` again back. `s` on the tree scopes the log to the node under
the cursor **and** shows it, in one keystroke. The `z` zoom key, the
`UiState::run_maximized` bool, the `RunZoomToggle` intent, the `zoom` keymap action
and the footer's `· maximized` tag are **deleted** — `z` is left unbound.

This **supersedes [ADR-0071](0071-split-run-view.md) in part**: its 50/50 body
geometry and the whole of its **slice B** (maximize/zoom). Everything else ADR-0071
decided stands — the pinned list-row header through the shared `layout::service_row`
seam, the single `ViewMode::Run{service, focus: Pane}` discriminator, `Tab` as the
pane key, `o`/`Esc` back to the list, the retirement of the node→log drill, and
**slice C**'s live cursor-scoping of the log.

## Why

**Neither half was big enough to read.** The bands are header (`TITLE_ROWS = 2`) ·
body · footer, and each pane spends another 2 rows on its own title
(`PANE_TITLE_ROWS`). On an 80x24 terminal the run footer sits at its 3-row rung, so
the body is 19 rows, the panes take 10 and 9, and the operator reads **8 tree rows
and 7 log lines**. One failed leaf's auto-expanded body fills the tree half by
itself, and 7 lines is less than a single command's output. Full-screen, the same
terminal gives the shown pane 17 body rows — more than double either half.

**Zoom was a third mode nobody needed.** `z` already produced exactly the
full-screen pane this record makes the default; it was simply not the default. And
it doubled the state space everywhere: a `maximized` axis ran through the footer
builder, the legend grid rungs, the geometry and every render test — for a mode an
operator turns on once and leaves on.

## What changes

- **Entry focus.** `enter_run_view` opens `Run{service, focus: Pane::Log}`. The
  `run_maximized = false` reset goes with the field. Everything else it does is
  unchanged: the collapse overrides are cleared, both scrolls reset (tree following
  the frontier, log following the tail), the scope is off, and the tree cursor lands
  on the first root — so the tree is ready behind the log. `o` **always** opens on
  the log; the last shown pane is deliberately not remembered.
- **`focus` now means "drawn", not just "keyed".** `split_geometry` loses its
  `maximized` parameter and hands the whole body band to `focus`; the hidden pane
  keeps a zero-**height**/full-**width** rect, which is what keeps its stamped
  `content_w` real (its builder never hits a width-0 wrap edge) while its `*_body_h`
  falls to 0. `render_split` draws one pane on a `match focus`. **Both** pane views
  are still built every frame — that is what keeps the hidden pane's scroll clamp
  and the log's physical-row eviction honest — and each pane keeps its own scroll
  position across `Tab`, because the hidden pane's `TreeScroll`/`LogScroll` value is
  never touched by a 0-row viewport stamp.
- **`pane_title` is always BOLD.** The focused/dim contrast had a second title to
  contrast against; now the title is simply the one thing on screen naming which
  pane you are in (`Tree`, `Log · all`, `Log · <node>`).
- **`s` is pane-dependent.** From the **tree** it *sets* the scope and swaps to the
  log — "show me this node's output" — rather than toggling, so a second `s` from
  the tree can never land you on an *un*scoped log, which is never what the key
  means there. From the **log** it toggles the scope off/on in place and stays. Both
  arms re-follow the log, as slice C already did. Scoping still resolves live off
  the cursor, so a cursor move with the tree shown re-scopes the log behind it. A
  cursor on no node at all leaves the scope `None` and the title `Log · all`; `s`
  still swaps the pane, which is harmless and needs no guard.
- **Both frame keys name their destination** (the ADR-0066 §2 /
  `docs/tui-style.md` §7 pattern, as `v grouped`/`v flat` does): `Tab tree` while
  the log is shown, `Tab log` while the tree is; `s node output` on the tree (it
  goes somewhere), plain `s scope` on the log (it toggles in place, and the live
  scope is in that pane's own title). The help legend says the same thing in
  sentence case (`Show the tree` / `Show the log`, `Show this node's output` /
  `Scope log to node / all`).
- **The run footer now composes no `Hint::bare` at all**, so it contributes no grid
  header row. A confirmed filter's needle is the sole surviving example of that row.
- **No backward compat** ([ADR-0069](0069-no-backward-compat-before-1.0.md)): the
  `zoom` action leaves `DEFAULT_KEYS`, so a config carrying `output { zoom z }` now
  fails to load with the existing unknown-action error naming it. No alias, no
  silent ignore. `examples/keys.conf`, `docs/configuration.md` and `llms.txt` drop
  the row in the same commit.

## Consequences

- **Tree navigation is inert until a `Tab`.** Every `Tree*` intent is gated on the
  tree being the focused pane (`ViewMode::is_tree`), and that gate is unchanged —
  "focus owns the keys" is still the rule. Opening on the log therefore means the
  tree keys do nothing until the operator swaps to it, which is what the footer's
  own legend already tells them.
- **The header and the one footer stay pinned under both panes**, so the chrome does
  not move when `Tab` swaps the body.
- **`z` is free and stays unbound.** Re-binding it is a separate decision.

## Rejected

- **Keeping `run_maximized` as an always-true internal.** It would leave the doubled
  state space this record deletes, and reads as compat cruft under ADR-0069.
- **Remembering the last shown pane across re-entry.** `o` means "show me what this
  service is doing", and the answer to that is the log. A remembered pane makes the
  key's outcome depend on invisible history.
- **Keeping the 50/50 split as an option.** That is the third mode again, with a
  keymap action and a `maximized` axis behind it, for a layout the row budget shows
  is not readable at the sizes operators actually run.
