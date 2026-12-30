# ADR-0030 — TUI info/detail view (`i`) and the `Errors` column rename

Status: accepted. 2026-06-26. Adds a per-service **info/detail view** reachable with
`i` from the list, structurally parallel to the `l` log view (ADR-0027), and renames
the list's `Fails` column header to **`Errors`** (a label-only, cosmetic change). Both
land entirely inside the `afkd-tui` crate plus one threaded argument in
`afkd-app`'s poll loop.

**Builds on** [ADR-0025](0025-tui-list-view.md) (the list view this adds a detail page
beside) and [ADR-0027](0027-log-capture-seam.md) (the `l` log view whose pure-layout +
neutral-struct discipline the info view mirrors). Preserves the
[ADR-0024](0024-interactive-tui-dashboard.md) boundary: the pure layout
([`infoview.rs`]) holds no TTY and no `ratatui` types and is unit-tested without a
terminal; the shell is the lone module that maps it to widgets.

> **Extended by [ADR-0034](0034-tui-info-view-timing-and-trigger-detail.md):** the row
> contract below is superseded by ADR-0034's locked field set + order, which adds the
> `State`/`Started`/`Last run` timing rows and expands `Trigger` to per-kind detail.
>
> **Superseded in part (2026-07-17, "replace the list `Runs`/`Errors` with `Activity`").**
> The list view's two accumulator columns — `Runs` (the `fires` total) and the `Errors`
> cell renamed in §A — are **removed** and replaced by a single **`Activity`** column: the
> coarse age since the service last emitted observable output (a child/log `Frame::Log` or a
> trace `Frame::Trace`), rendered via the then-shared single-unit countdown shape
> (`5s`/`12m`/`2h`), blank when never active, ticking on the 1 Hz heartbeat between emissions.
> A group header rolls up to its **most-recent** member (max instant), not a sum. The client
> stamps `CardModel::last_activity_at` in the `apply_log`/`apply_trace` folds (no new wire
> data); the on-attach backfill seeds it from the latest run dir's file **mtime** as a
> recorded age so a just-attached client's replayed folds do not all read `0s`. The
> `fail`/`fires` counters remain first-class in **this** info view (`Failures`/`Runs`), which
> is what licenses dropping them from the list. Consequently `RUNS_COL_WIDTH`,
> `FAILS_COL_WIDTH`, `fails_style`, `Row::runs`/`fails`/`fail_count`, and the
> `NARROW_MAX_WIDTH` narrow-shed (Activity is the live signal, not a droppable accumulator, so
> it survives every width) are all removed. The at-a-glance "a fire failed" cue the red count
> carried now rides the 🔸 `WARN_ICON` flip (`card.fail > 0`) and the `✕` crash badge — there
> is deliberately **no** Activity-cell tint or new sigil (no alarm-red; the age renders
> neutrally). The `Fails → Errors` rename in §A is thereby retired along with the column.
> (Amended 2026-08-04: a width-keyed shed **is** back for the columns that remain —
> `shell::visible_columns` drops `Next Run`, then `Last Activity`, then `Trigger` as the
> terminal narrows, and never `Service`/`State`. The "survives every width" clause above stands
> only as the argument for deleting the `Runs`/`Errors` accumulators, not as a standing rule
> that the list must never shed; the shed only fires below the width at which the full set
> stops fitting a real name, where the layout was already truncating silently. Amended
> 2026-09-10: the shed order is now `Trigger`, then `Next Run`, then `Last Activity` — the
> static cadence label the `.conf` already states goes before the two live clocks, so a narrow
> terminal keeps the age this ADR calls the live signal longest.)
>
> **Superseded in part (2026-07-23, "the run dirs are the last-activity record").** The
> 2026-07-17 amendment above left `Last Activity` **since-boot and client-guessed**, which
> reads wrong twice after a daemon restart: a service that has not emitted since boot crosses
> `last_activity_ms: None` and renders blank, and one whose boot lifecycle happened to narrate
> renders the *restart's* age rather than its own last run's. Three corrections, all on the
> daemon so both transports read one number:
>
> 1. **The daemon boot-seeds the column from its run dirs.** `SocketHost::start` walks each
>    seeded service's `~/.afkd/runs/<segment>/`, takes the newest **real** (trace-bearing) run
>    dir's `max(run.log, trace.jsonl)` mtime, and anchors it as `boot − age` on its own
>    monotonic clock (ADR-0068 decision 5: the daemon keeps no ring, the durable per-run files
>    *are* the record, so this needs no new on-disk state). The read happens before `Inner`
>    exists, so no filesystem call joins the registry lock. Best-effort: no home / no service
>    dir / no real run ⇒ no entry ⇒ blank, which is the honest reading for a service that has
>    never run. An abandoned arming dir (minted, `run.log`-only) is **not** a run.
> 2. **The client's file-mtime fallback is removed**, along with the un-filtered
>    `latest_run_dir` picker that fed it — the one path that reported an arming dir's mint time
>    as activity. The wire's `last_activity_ms` is now the single source on **both** transports;
>    the local backfill re-asserts it (blank included) rather than reading disk itself.
> 3. **The column counts output from a *run* only.** The deferred question — whether the boot
>    lifecycle's own narration should stamp it — is decided **no**, on both sides of the wire:
>    the daemon gates its two sink stamps on `Inner::fire_started_at` holding the service, and
>    the client gates its two fold stamps on `CardModel::in_flight_since.is_some()`. `init`,
>    `cleanup`, and the boot sandbox narration emit no fire-boundary events, so neither is set
>    while they run. Gating only the daemon would leave a dashboard held open across a restart
>    re-anchoring on the narration it receives live — the same bug, on the one client the seed
>    cannot reach — and would give one column two definitions. Consequence: a service whose
>    *only* output ever is init narration now reads blank rather than the boot age, and a
>    first-ever fire reads blank until its first in-fire output (the elapsed rides the `▶ Busy`
>    badge meanwhile).
>
> Known residual: nothing persisted distinguishes an init-lifecycle run dir from a keyless
> scheduled one, so the seed can pick a *previous* boot's init dir for a sandboxed service that
> has not fired since. Fixing it needs a run-kind marker on disk; the seed is taken before this
> boot mints anything, so a service that fired before a restart reads the true run.
>
> **Superseded in part (2026-06-30, "drop the separate err counter").** The list-row
> `Errors` cell described below combined the `fail` count with a `· err M` suffix for
> afkd's swallowed diagnostics. That suffix is **gone**: under Option B the list `Errors`
> cell is now the **bare `fail` count** and the swallowed-diagnostic tally is surfaced
> *only* in this info view's `Diagnostics (swallowed)` row. The reasoning was that a
> healthy, idle service that merely had a background poll hiccup rendered `0 · err 2` and
> read as broken. Consequently the `· err M` suffix, the `FAILS_COL_WIDTH = 11` sizing it
> forced (now `6`, matching `Runs`), the shared `layout::errors_cell` helper (removed),
> and `fails_style`'s `fail==0 && errors>0` yellow-warning branch (removed) are all
> superseded. The `Fails → Errors` header rename in §A stands; only the cell's *content*
> changed.
>
> **Extended (2026-09-01, "a service says what it is for").** The page opens with a
> full-width **`About` band** above the panel grid, carrying the service's own
> `description STRING` — a new single-instance, interpolable service key (1–200
> characters, no control characters, validated at load). It is drawn as one
> bordered panel spanning the whole inset body, not a row inside `Overview`: the two-column
> grid gives `Overview` ~48 cells, which would ellipsize a sentence into uselessness. The
> band is therefore **not a [`Section`]** and ADR-0034 §C's locked *row* set is unchanged —
> a band is not a row, so the section-set assertions and the row contract both stand
> untouched. A service naming no description has `InfoView::about == None`: no split
> happens, nothing is drawn, and no row is spent.
>
> The wrap is a pure helper (`infoview::wrap_about`) taking the width **as data**, the way
> `legend::wrap_hints` does for the footer, so the ADR-0024 boundary holds — no `ratatui`
> type and no terminal on the pure side. It fills at most `ABOUT_MAX_ROWS = 2` rows of
> display cells (`unicode-width`, so a CJK or emoji sentence breaks where it paints) and
> ellipsizes the last row through `treeview::truncate_width` when text is left over. The
> band takes the neutral styling every non-`State` value has; `State` stays the page's one
> coloured accent.
>
> **Height cost, accepted.** The page already overflows 80×24 (five panels need ~26 body
> rows against ~21 available); a one-line band costs 3 more, a two-line one 4. The one
> mitigation taken is placement — the band is drawn first, so it is the part that never
> falls off the bottom. A description is **cosmetic, not identity**: `StripSpans` zeroes it,
> so re-wording a running service is never a stale mark; the new sentence reaches an
> attached client through the reload's own `wire_meta` diff and a late attach through the
> snapshot, so both roads read the same text.
>
> [`Section`]: ../../crates/tui/src/infoview.rs

## Context

The list view shows per-service counters (runs, errors, activity, elapsed) but no
single-service detail surface; the only drill-in is the `l` log view, which is a live
scrollback, not a summary. An operator inspecting one service wants its trigger
configuration, run count, last error, and total run time in one calm page.

The list's failure column was labelled `Fails`. At the time of this ADR the visible value
was the per-fire `fail` count plus a `· err M` suffix for afkd's own swallowed trigger
diagnostics (ADR-0027's `Errored` events), and `Errors` read more naturally for that
combined cell. (The 2026-06-30 follow-up later dropped the suffix — see the superseding
note above — so the cell is now the bare `fail` count, but the `Errors` label stays.)

## Decision

### A. Rename `Fails` → `Errors` (label only)

Only the visible header string in `COLUMN_HEADERS` moves. The cell value, the `· err M`
suffix, the column width (`FAILS_COL_WIDTH`), and the `fails_style` colour decision are
untouched. The internal identifiers (`Row.fails`, `fails_style`, `FAILS_COL_WIDTH`, the
`fail`/`errors` model counters) are **deliberately kept** — they map to the `fail`
counter, and renaming them would blur into the separate `errors` concept and inflate the
diff well past the cosmetic intent.

The renamed header still primarily shows the `fail` count, not the internal `errors`
(swallowed-diagnostic) counter. At the time of this ADR the list cell was **not**
un-conflated (the compact `N · err M` cell stayed), and the info view mitigated the
sharpened overlap by breaking that one cell into two explicitly-labelled rows. The 2026-06-30
follow-up went further: it dropped the `· err M` suffix from the list entirely (see the
superseding note above), so the list cell is now the bare `fail` count and the info view's
two rows — `failures` (the service's own `fail` count) and `diagnostics (swallowed)`
(afkd's `errors` counter) — are the *sole* place the two counts are surfaced.

### B. Info / detail view (`i`)

Structurally parallel to the log view:

| Concern         | Log view (existing)            | Info view (new)                  |
|-----------------|--------------------------------|----------------------------------|
| Intent          | `UiIntent::LogToggle/LogExit`  | `UiIntent::InfoToggle/InfoExit`  |
| View state      | `ViewMode::Log{service}`       | `ViewMode::Info{service}`        |
| Pure layout     | `logview.rs` → `LogView`       | `infoview.rs` → `InfoView`       |
| Shell render    | `render_log`                   | `render_info`                    |
| Shell key table | `translate_log_key`            | `translate_info_key`             |
| Model accessors | `is_log_view`/`log_card`       | `is_info_view`/`info_card`       |

The info view is a **static detail page** — no scrollback, no `LogScroll`, no scrollbar,
no viewport stamping — so it is simpler than the log view. Its key table is just
"exit + quit": `i`/`Esc` return to the list; `q`/`Q`/Ctrl-C quit. Everything else is
inert.

`i` is a **list-mode affordance**. Inside the log view `i` keeps its `LogScrollUp`
meaning (the scroll-up key) — the info view is reached only from the list, a symmetric
list↔info toggle exactly like list↔log. The collision is resolved by view context, not
by changing the log key.

**Detail content.** The four required rows, plus a bonus `sandbox` row, are emitted as
neutral `(label, value)` pairs so the shell owns all alignment/styling (the ADR-0024
boundary):

- **trigger** — `card.trigger_label` (the compact label seeded from config; richer
  trigger config through the seam is a possible follow-up, not done here).
- **runs** — `card.fires`.
- **failures** — `card.fail`, the service's own failed-fire count, on its own row.
- **diagnostics (swallowed)** — `card.errors`, afkd's swallowed-trigger diagnostics, on
  its own row. Originally the §A mitigation for the list cell's compact `N · err M`; since
  the 2026-06-30 follow-up dropped that suffix (superseding note above), this row is now
  the *only* surface for the swallowed-diagnostic count. (The `layout::errors_cell` shared
  helper that once formatted the combined list cell was removed with the suffix.)
- **total run time** — `layout::format_elapsed(busy_total + live in-flight remainder)`.
  The word-form duration formatter is shared with the list's `Elapsed` cell (made
  `pub(crate)`) for the same anti-drift reasoning.
- **last error** — `card.last_error`, or an explicit `none` when clean.

**New retained model data.** Two plain fields on `CardModel`:

- `last_error: Option<String>` — set from the `FireFailed` and `Errored` arms (the two
  places a fault reason is known), `None` until then. The existing `breadcrumb` is
  overloaded (last step entered *or* last failure reason), so it cannot honestly stand in
  for a fault-only record.
- `busy_total: Duration` — the cumulative wall time of **completed** fires this session.
  `complete_fire` now takes the completion `at` and folds in
  `at - in_flight_since` before clearing the marker (both callers already carry `at`).

**`busy_total` semantics.** The stored field is the sum of **completed** fire durations
for the session — a still-in-flight fire folds in only on completion. To keep the "total
run time" line honest for a busy service (rather than showing `0s` for a long-running
fire still in flight), `info_view` adds the live remainder `now - in_flight_since` of any
open fire at render time. `info_view` takes `now` as data for exactly this reason, so the
headline number reflects both completed and currently-running work.

No engine/event vocabulary changes: the reasons already arrive on `FireFailed`/`Errored`
and `at` already arrives on the fire-completion events, so no non-TUI crate changes
beyond threading one `is_info: bool` through `Shell::poll_control` →`translate_key`
(matching the existing `is_log` bool — an enum refactor was considered and rejected as
unnecessary churn).

`begin_quitting` already forces `ViewMode::List`, so entering quitting mode drops an open
info view onto the ADR-0026 drain frame with no extra code; the app's `apply_intent_gated`
already gates intents while quitting, so `i` cannot re-open the detail page mid-drain.

## Consequences

- One new pure layout module (`infoview.rs`), unit-tested without a terminal.
- The `i` key is now bound in two contexts (list → open info; log → scroll up),
  documented and guarded by a regression test.
- A small amount of new retained per-card data (`last_error`, `busy_total`).
- The `Errors` header and the internal `fails` identifiers now differ in spelling — an
  intentional trade to keep the diff cosmetic.
