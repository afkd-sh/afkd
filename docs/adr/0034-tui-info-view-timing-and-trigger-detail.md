# ADR-0034 — TUI info view: timing rows and richer trigger detail

Status: accepted. 2026-06-27. Extends the per-service info/detail view (ADR-0030)
with three **timing rows** (`State`, `Started`, `Last run`) and an **expanded
`Trigger`** line, and locks the field set + order. The work lands inside `afkd-tui`
(the pure timing math) plus the app's seed/reconcile wiring (the formatting locus +
the one-shot wall-clock anchor). It **extends** [ADR-0030](0030-tui-info-view.md)'s
row contract.

**Preserves** the [ADR-0024](0024-interactive-tui-dashboard.md) boundary: the pure
layout ([`infoview.rs`]) holds no TTY, no `ratatui` type, and **no clock**, and is
unit-tested without a terminal. The settings tree stays in `afkd-config`/the app
([ADR-0030](0030-tui-info-view.md)'s formatting discipline); the pure core only ever
sees pre-rendered `String`s.

## Context

The info view (ADR-0030) showed `Trigger` (the compact list label), `Runs`,
`Failures`, `Diagnostics (swallowed)`, `Total run time`, `Last error`, and `Sandbox`.
An operator inspecting one service also wants to know *when* it last started, *how
long* it has been in its current state, *when* it last fired and with what outcome,
and the trigger's actual configuration — not just `interval 30s` but each setting.

Two design tensions had to be settled:

- **A clock in a clock-free core.** The pure model takes time as data (`now`,
  `started`); a time-of-day display needs the real wall clock, which the core must
  not read.
- **The settings tree must not enter the core.** Per-kind trigger formatting reads
  the config settings tree, which the ADR-0030/ADR-0024 boundary keeps out of
  `afkd-tui`.

## Decision

### A. The wall-clock anchor — one read, pure projection

The app reads the real clock **once** at seed time via
`afkd_system::SystemWallClock` (`civil_now("")` → system-local civil time) and stores
seconds-since-local-midnight as `DashboardModel.started_tod`. The pure core projects
any later instant `t`'s time of day by integer arithmetic over data it already holds:

```
tod(t) = (started_tod + (t − started).as_secs()) mod 86_400
```

No `chrono`/`SystemTime`/clock read enters `afkd-tui`; `info_view(model, now)` keeps
its monotonic `now` hand-off. The anchor reuses the same `started` monotonic origin
the header uptime projects from, so the whole view shares one time origin. *Rejected:*
re-reading the wall clock every frame (a clock read into the pure hot path / the
`info_view` boundary).

*Tradeoff, recorded:* across a long suspend / NTP step the displayed `HH:MM:SS` can
drift from the true wall clock (it tracks the monotonic clock from the launch anchor).
This is accepted and consistent with the header uptime (same origin) and the
session-relative stance of the view.

### B. The formatting locus — app-side, pre-rendered

Per-kind trigger detail is formatted **app-side** (`trigger_detail(service)`) and
handed across as a pre-rendered string, exactly as `trigger_label` already is. The
pure `info_view` passes the stored string through. `trigger_detail` is a **new
field** on `CardModel`, parallel to `trigger_label` — the list view keeps its compact
cadence cell (`interval 30s`), the info view gets the expansion. For kinds outside the
expansion set, `trigger_detail` falls back to the bare kind.

### C. The field set and order (locked)

`Trigger`, `State`, `Started`, `Runs`, `Failures`, `Diagnostics (swallowed)`,
`Total run time`, `Last run`, `Last error`, `Sandbox`.

### D. The `State` row — three families

Keyed off the badge:

- **active/transitional** (`Starting`/`Idle`/`Stopping`/`Exiting`):
  `<Word> for <elapsed>`.
- **in flight** (`Busy`): `Busy <elapsed> (running)`.
- **terminal** (`Stopped`/`Crashed`), anchored to a wall-clock moment:
  `<Word> since <HH:MM> (<elapsed> ago)`.

`<elapsed>` is the time in the current state (`now − state_entered_at`) via the
existing `format_elapsed`. The terminal "since" wall-clock is **HH:MM** (minute
precision); `Started` and `Last run` use **HH:MM:SS**.

`state_entered_at` is maintained in one place: `CardModel::enter` stamps it **only on
a real badge change**, so a no-op transition does not reset the duration, and every
badge write in the fold routes through it.

### E. The per-kind trigger-detail format

`<kind>` plus ` · <key> <value>` per **present** key, raw values echoed from the
settings tree. Only keys actually set are shown; an absent key, a kind not in the set,
or a read that yields nothing degrades to the bare kind. List-valued keys are
space-joined; scalar keys are echoed verbatim (durations/times read exactly as
written).

| kind | keys (in order) | list-valued |
|---|---|---|
| `interval` | `every` | — |
| `daily` | `at` `days` `timezone` | `at`, `days` |
| `hourly` | `at` `between` `days` `timezone` | `at`, `between`, `days` |
| `watch` | `paths` `events` `glob` `debounce` | `paths`, `events`, `glob` |
| `trello` | `board` `pick_from` `poll_interval` `max_attempts` | — |

Worked examples:

- `interval · every 30s`
- `daily · at 09:00 · days mon tue · timezone Asia/Tokyo`
- `hourly · at :15 · between 08:00 20:00`
- `watch · paths docs/ · events modify · glob **/*.md · debounce 500ms`
- `trello · board myboard · pick_from Inbox · poll_interval 10s · max_attempts 1`
- `gitea` (bare), `none`/unknown → bare kind.

**Gitea is explicitly excluded** from the expansion set: it degrades to the bare
`gitea`/`gitea_pr_review` kind, the same value those rows show today.

### F. The `Last run` outcome vocabulary

The compact parenthetical reads `(<outcome>, <duration>)` with lowercase `ok` /
`failed` — a terse value, not a status state word (the ADR-0032 casing system reserves
the capital lead for status *states*). A **completed** run always wins; when there is
none but a run is in flight, the row shows the current run as `HH:MM:SS (running,
<elapsed>)` — its start time plus the same live tail `Total run time` folds from — so a
service running its first fire never reads `none`. The empty form `none` (matching `Last
error`) is left only for a never-run idle service. `Last run` carries the *outcome word*
+ duration; `Last error` still holds the fault *reason*.

## Consequences

- `CardModel` gains `trigger_detail`, `started_at`, `state_entered_at`, and
  `last_fire`; `DashboardModel` gains `started_tod` + `set_started_tod`. The seed
  signatures are unchanged — the new instants are stamped inside `DashboardModel::seed`
  and the `Added` fold from the `started`/`at` they already carry, so no test
  construction site churns.
- `ServiceEvent::Added` gains a `trigger_detail` field so a reconcile-added service
  gets full detail too (it is app-synthesized; `ChannelReporter` is untouched).
- A reconcile-added (Stopped) service's `Started` row shows its add instant rather
  than a real start; it self-corrects on the first `Start` (the `Starting` fold
  re-anchors `started_at`). Minor, documented, not special-cased.
- Per-kind formatting is tested app-side (it cannot be asserted through `info_view`
  without leaking the settings tree into the core); a pure passthrough test proves the
  core renders whatever string it is handed.

[`infoview.rs`]: ../../crates/tui/src/infoview.rs
