# ADR-0071 — The combined split run view (`o`): header + tree + log with per-pane focus

Status: accepted, 2026-07-19; **superseded in part by
[ADR-0076](0076-one-pane-output-view.md)** (2026-08-21) — the 50/50 split geometry
and the whole of **slice B** (maximize/zoom) are retired for **one full-screen pane
at a time**: `o` lands on the log, `Tab` swaps panes, `z`/`run_maximized`/the `zoom`
action/the `· maximized` tag are deleted, and `s` from the tree scopes the log *and*
shows it. The rest of this record stands as shipped — the pinned list-row header, the
single `ViewMode::Run{service, focus: Pane}` discriminator, `Tab`, the retired
node→log drill, and slice C's live cursor-scoping. The body below is the historical
record of what shipped in July. The `afkd top` per-service run surface is
**one** view again. `o` no longer opens a standalone full-screen run tree with
the flat log as a node-drilldown; it opens a **combined run view** — a pinned
list-row **header**, the collapsible run **tree** (top ~half) over the flat
**log** (bottom ~half), both live, with **one pane focused** at a time and `Tab`
switching focus. This **subsumes** the standalone tree view
([ADR-0068](0068-run-trace-seam-and-run-tree.md)) and log view
([ADR-0027](0027-log-capture-seam.md)) into two panes of one view, and **retires
the node→log `o`-drill** (the log is now always visible beside the tree, so
there is nothing to drill *into*). Unlike the design-only ADRs it names, this one
**ships code** — it is the first (core) slice of the split; maximize/zoom (B) and
cross-pane node→log scoping (C) are separate changes that build on it. **Slice B
(maximize/zoom) shipped**: `z` maximizes the focused pane to the full body height
(hiding the other), `Tab` while zoomed swaps which pane is shown full-height, and
`z` again returns to the 50/50 split — a single `UiState::run_maximized` bool the
geometry reads (header + footer stay pinned; the footer advertises `z zoom`/`z
split` and a `· maximized` tag). **Slice C (cross-pane node→log scoping) shipped**:
`s` scopes the log pane to the tree cursor node's own output (both panes stay
visible — no full-screen swap), scoping is resolved **live off the cursor** so
moving the tree cursor makes the log pane follow, and `s` again un-scopes back to
the whole-service log. It reuses the shared `LogRing::node_entries` filter the tree
body rows fold (`logview::expand`/`physical_rows` gain a `scope: Option<u64>`), a
single `UiState::log_scoped` bool, and shows the current scope in the log pane's own
title (`Log · <node>` vs `Log · all`) — the footer's `s scope` key stays stateless.

## What changes

- **State.** `ViewMode::Log{service}` and `ViewMode::Tree{service}` collapse into a
  single `ViewMode::Run{service, focus: Pane}` with `enum Pane { Tree, Log }`
  (`crates/tui/src/model.rs`). `List` and `Info` are unchanged. The only new state
  is the one `focus` discriminator; both panes keep their existing per-pane scroll
  state (`tree_scroll`/`tree_cursor`, `log_scroll`) untouched.
- **Pane-focus predicates.** `is_tree()`/`is_log()` (and the `is_tree_view()`/
  `is_log_view()` model wrappers) narrow from "which standalone view" to "which
  **pane** is focused" (`Run{focus:Tree}` / `Run{focus:Log}`); `tree_service()`/
  `log_service()` both resolve the `Run` service under **either** focus, so both
  pane builders (`treeview::tree_view`, `logview::log_view`) keep working
  unchanged. Their disjunction (`is_log || is_tree`) is "the run view is open".
  This keeps `poll_control`'s signature and the two `app::top` callers unchanged.
- **Intents.** `TreeOpen` opens `Run{sel, Tree}` (tree cursor on the first root,
  the log fresh-following the tail); `TreeExit` (`o`/`Esc`) leaves whole to the
  list; a new `RunFocusToggle` (`Tab`) flips `focus`. The removed
  `LogToggle`/`LogExit`/`TreeOpenLogAtNode` intents, the `open_log_at_node`
  handler, the `log_from_tree` state, and `LogScroll::freeze_at`/
  `logview::first_row_of_node` (the node-anchored log jump) are all gone
  ([ADR-0069](0069-no-backward-compat-before-1.0.md): removed, not aliased).
- **Draw.** One new render entry, `draw_split`/`render_split` (`crates/tui/src/
  shell.rs`), lays out four bands — header (`TITLE_ROWS`) · tree pane · log pane
  (an even `Ratio(1,2)` body split) · one footer — and delegates the pane bodies
  to `render_tree_pane`/`render_log_pane` (the old `render_tree`/`render_log`
  body+scrollbar logic, parameterized by an explicit `Rect` and dropping their
  baked footer). The old `draw_tree`/`draw_log` and the standalone `translate_
  tree_key`/`translate_log_key` are deleted.
- **Header = the list row.** The header is the selected service's `Row` through the
  **shared** `layout::service_row` seam — the *same* builder `list_view`'s `to_row`
  uses — so the header can never drift from the list row it mirrors (a parity test
  asserts the two are byte-identical over an adversarial BUSY fixture). It renders
  as a one-row `Table` with the list's columns/widths but **no** column-header line
  (the row is self-describing: `🔷 svc  ▶ Busy 11m 52s   trigger   1s ago`).
- **Focus affordance.** Each pane's title is a fixed `Tree`/`Log` label styled
  **BOLD** (focused) / **DIM** (unfocused) — modifier-based, so the mark survives
  `NO_COLOR`. The `afkd › svc · state` title the panes used to carry is retired
  from the split (the header already names the service; the neutral view structs
  keep their `title` field for the builders' scroll-math tests).
- **Footer.** One focus-aware footer (`treeview::split_footer(focus, following)`):
  the focused pane's nav-key hints (`treeview::tree_nav_hints` /
  `logview::log_nav_hints`) plus the shared `Tab switch · o/Esc back · ? help ·
  q quit` tail, bracket-free and `NO_COLOR`-safe. `following` reads the **focused**
  pane's own follow state.
- **Timers.** `draw_split` reads the civil clock **once** and threads it into both
  builders + the header, and stamps both viewports + the log content width per
  frame — the same quantized-render-clock hand-off `draw_list` uses, so a nav
  keypress never advances a timer.

## Why one view, not two

You can never see the tree and the log together in the toggled model, and neither
identifies which service you are looking at. The split answers both: the header is
self-identifying, and the tree's *shape* reads beside the log's *stream* at once —
the node→log drill (open the log frozen at a node's first line) existed only
because the two surfaces were mutually exclusive, and it is exactly what this slice
removes as no longer needed (the whole-service log is always in view; node-scoped
log follow returns as slice C, on top of this split).

## Alternatives rejected

- **Keep `Tree`/`Log` and add `Run` alongside.** Leaves two never-entered
  variants and dead `draw_tree`/`draw_log`/`translate_*_key` — a soundness smell,
  and this view subsumes the standalone ones.
- **A `bool render_footer` / nested-frame hack on the full-screen renderers.**
  Leaves the standalone dispatch alive and muddies the geometry; extracting the
  `*_pane` renderers (body/scrollbar byte-identical) is cleaner than duplicating.
- **A per-pane border for the focus mark.** A bold/dim *title* survives `NO_COLOR`
  and costs no rows; borders would eat the tight vertical budget.

Non-goals (separate changes): maximize/zoom a pane to full screen (slice B), and
cross-pane node→log scoping — the log following the focused tree node (slice C).
