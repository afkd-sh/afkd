# ADR-0048 — A `monthly` day-of-month trigger

Status: accepted. Additive — a new core trigger kind alongside `interval`/`daily`/
`hourly`/`watch`; no existing config breaks.

**Extends [ADR-0016](0016-watch-daily-hourly-triggers.md)** (the three host-native
wall-clock/filesystem triggers, the `WallClock` seam, the pure schedule arithmetic,
the serial single-slot fire helper) with a fourth core, host-native trigger. It adds
**no vendor name** and reuses every seam ADR-0016 established; the only genuinely new
machinery is calendar-accurate month walking and a trigger-level config warning.

---

## 1. Context

ADR-0016 gave afkd a wall-clock ladder — `interval` (relative gap) → `daily`
(absolute time of day) → `hourly` (absolute minute each hour). What it cannot express
is a **calendar day-of-month** cadence: `daily { days mon }` gives you *weekly*, but
nothing keys off "the 1st", "the 15th", or "the last day of the month". A monthly
report, a month-end reconcile, and a mid-month sweep are all common wants that today
force a hand-rolled `interval` poll with a date check in the body.

ADR-0016 §8 explicitly deferred a general `cron`/`schedule` kind (arbitrary calendar
expressions) as out of scope, noting that "`daily`/`hourly` cover the common cases
cleanly; a general `cron` kind is a separate, additive trigger." `monthly` is exactly
that separate, additive trigger for the day-of-month case — not a `cron` overload,
just one more rung on the ladder, structurally `daily` with the weekday filter swapped
for a day-of-month list.

---

## 2. Decision — a fourth core wall-clock trigger

```
service monthly_report {
  work_dir "/path/to/repo"

  trigger monthly {
    day      1 15 last                  # 1..=31 and/or `last`; a list, deduped + sorted
    at       "09:00"                    # one or more wall-clock times (24h)
    timezone "Asia/Kolkata"             # default: system local
  }

  run { run_agent reporter { prompt """…""" } }
}
```

`monthly` is a **core** trigger, registered next to `INTERVAL_KIND` in the factory map,
naming no vendor. It implements the existing `Trigger`/`drive` seam unchanged, so the
supervisor, the `init`/`drive`/`cleanup` lifecycle, and `StopToken` shutdown all apply
for free — exactly as they do for `daily`/`hourly`. It reads civil time through the
same `WallClock` seam and waits on the same monotonic `Clock`.

The keys mirror `daily`, swapping the weekday `days` flag-list for a day-of-month `day`
list: `day` / `at` / `timezone`, validated by a `reject_unknown` whitelist with the
ADR-0004 §3 "did you mean …?" hint.

---

## 3. Decided semantics

All five design questions were settled before implementation:

1. **Overshoot = warn + skip (no clamp).** A numeric `day` above 28 (`29`/`30`/`31`)
   is **legal**. At load it earns a non-fatal config **warning** naming the value(s)
   and the months they are skipped in. At runtime the schedule fires only on days that
   actually exist that month — so `day 31` runs seven months a year and silently skips
   Feb/Apr/Jun/Sep/Nov. afkd does **not** clamp to month-end or shift the date: you
   configured it that way. (Use `day last`, below, when you mean "the last day.")

2. **`day last` fires every month.** The `last` keyword resolves to each month's
   **actual** last day — 28/29/30/31 as appropriate — so `day last` fires every month
   and, because it never names a day that doesn't exist, **never overshoots or warns**.

3. **`day` is a list.** `day 1 15 last` mixes numerics and `last`, mirroring `daily`'s
   `days`. The numerics are de-duplicated and sorted.

4. **`at` mirrors `daily`.** Identical behaviour: `at` is required and non-empty, each
   entry a `"HH:MM"` 24-hour time.

5. **DST mirrors `daily`/`hourly`.** The schedule arithmetic compares civil
   minute-of-day against the target and reads only the injected `CivilTime` and an
   opaque zone name; a wall-clock `at` that is skipped (spring-forward) or repeated
   (fall-back) resolves in the `afkd-system` adapter exactly as it does for the other
   wall-clock kinds — "fire once, on the first real occurrence."

Two further decisions the design left to implementation:

- **`day` is required + non-empty.** A `monthly` with no day-of-month can never fire,
  so it is a fault (`require_non_empty` on the combined numeric ∪ `last` set), exactly
  as `at` is required.
- **Skipped-month set = months shorter than the largest overshoot day.** A month lacks
  the configured day iff its length `< max(overshoot)`, so `max = 31` yields
  `Feb/Apr/Jun/Sep/Nov` and `max ∈ {29, 30}` yields `Feb`. February is named on a
  **non-leap basis** — a `day 29` in a leap February does occur, but the nudge is
  conservatively phrased "skipped in Feb"; the runtime schedule is exact regardless of
  the nudge text.

---

## 4. Implementation — mirror `daily`, add two new pieces

`monthly` reuses every seam `daily` established: `parse_times_of_day` /
`require_non_empty` / `reject_unknown` in `afkd-config`; `gap_to_minute_boundary` /
`NextFire` / `MAX_WAIT` and the shared drift cap in `afkd-engine`; `drive_wall_clock`
in the trigger; `SystemWallClock` in the app factory; and the `validate_report`
warning surface in `afkd-app`. Only two pieces are genuinely new:

- **Calendar-accurate month walking.** `daily`'s weekday `.succ()` walk cannot resolve
  month lengths, so `MonthlySchedule::next_gap` walks **month by month** over a bounded
  `SEARCH_MONTHS` horizon, resolving each month's real firing days (`{d ∈ days :
  d ≤ days_in_month}` plus the last day when `last`) and taking the first candidate
  strictly after now. It uses a serial day-number (Hinnant's proleptic-Gregorian
  `days_from_civil`, standard, no external crate) and a `days_in_month` leap-year
  helper. `SEARCH_MONTHS = 4` covers the proven worst case — a `day 31`-only schedule
  at `now = Jan 31` (just past today's fire) skips Jan and Feb and lands on Mar 31,
  offset 2 — with a margin, and a degenerate all-overshoot schedule with no reachable
  day in the horizon degrades to the capped re-poll, never an infinite loop.

- **A trigger-level config warning channel.** Trigger factories returned no warning
  channel; `monthly`'s overshoot needs one. `BuiltTrigger` gains a
  `warnings: Vec<ConfigWarning>` field (every existing factory sets it empty). The
  `MonthlyDayOvershoot` warning is built **in the app factory** — the one place that
  knows the service name (via `ServiceCtx.service_name`) — from the overshoot data the
  config layer exposes (`MonthlyConfig::overshoot_days()` + the `day` source line),
  with `file` left empty and stamped with the root config path at the
  `collect_wiring_errors` seam via `with_source_file`. This is the exact
  producer-fills-semantics / seam-stamps-`file` split `UnknownModel` already uses, and
  it keeps the vendor-blind wiring from learning any trigger semantics.

The overshoot warning is surfaced by the **`validate`** CLI only: the run path drops
`built.warnings` exactly as `build_services` drops the worker warnings (re-emitting on
run would double-print), and `doctor`'s render filters to `UnknownModel`. Nothing
requires `run`/`doctor` to print the overshoot; a future change wanting `doctor` parity would
widen that filter.

---

## 5. Crate placement (extends ADR-0016 §7)

| Concern | Home |
|---|---|
| Parse + validate `monthly` settings (`reject_unknown`, `day`-list `1..=31`/`last`, `at` `HH:MM`); expose overshoot data | `afkd-config` |
| `MonthlySchedule` (month-walk arithmetic, `days_in_month`, serial day-number) + `MonthlyTrigger` (delegates to the shared `drive_wall_clock`) | `afkd-engine` |
| The `WallClock` impl (OS clock + IANA database) | `afkd-system` (unchanged) |
| Register `MONTHLY_KIND`; build the `MonthlyDayOvershoot` warning + stamp its `file`; the `MonthlyDayOvershoot` variant + its `Display` | `afkd-app` / `afkd-config` |

---

## 6. Consequences

- **The wall-clock ladder gains a calendar rung.** `interval` → `daily` → `hourly` →
  `monthly`, all behind the one unchanged `Trigger`/`drive` seam. Weekly stays
  `daily { days … }`; day-of-month is now first-class.
- **Overshoot is honest, not magic.** afkd never silently clamps `day 31` to a
  month-end it didn't ask for; it warns and skips, and offers `day last` for the
  "last day of every month" intent.
- **Zero change to existing triggers, lifecycle, or shutdown.** The new warning
  channel is additive (every other factory returns none); no existing kind's behaviour
  moves.
- **A general `cron` is still deferred.** `monthly` covers the day-of-month case
  cleanly; arbitrary crontab expressions (month, weekday-of-month, ranges/steps) remain
  ADR-0016 §8's deferred, separate feature.
