# ADR-0054 — Ordinal weekdays (`first-mon`, `last-fri`) in `monthly`'s `day` list

Status: accepted. Additive — a widening of one existing key's token vocabulary on one
existing trigger; no new key, no new block, no new trigger kind, and no existing config
breaks.

**Extends [ADR-0048](0048-monthly-trigger.md)** (the `monthly` day-of-month trigger, its
`day` flag-list, the warn-and-skip overshoot rule, and the trigger-level warning
channel) with a second kind of day token. It reuses every seam ADR-0048 established and
adds no dependency: the calendar arithmetic it needs is `days_from_civil` +
`days_in_month`, both already in `afkd-engine`.

---

## 1. Context

The wall-clock ladder — `interval` → `daily` → `hourly` → `monthly` — has no rung for
"the first Monday of the month". `daily { days mon }` fires on *every* Monday with no
way to select which one, and `monthly { day 1 }` keys off the date, not the weekday. The
only expression today is an `interval` poll with a date check hand-rolled in the body —
exactly the workaround ADR-0048 §1 set out to remove for day-of-month. This is the same
argument, one step further.

ADR-0016 §8 and ADR-0048 §6 both defer a general `cron` kind. **This record does not add
one** (§4).

---

## 2. Decision — widen the `day` vocabulary

Ordinal-weekday tokens go **into the existing `day` flag-list**:

```conf
trigger monthly {
  day      1 last first-mon last-fri
  at       "09:00"
  timezone "Asia/Kolkata"
}
```

- Grammar: `<ordinal>-<weekday>`, one bare word.
- Ordinals: `first` `second` `third` `fourth` `fifth` `last`.
- Weekdays: `mon` `tue` `wed` `thu` `fri` `sat` `sun` — the exact vocabulary `daily`'s
  `days` uses. The config layer reuses that word set (`WEEKDAY_TOKENS`); it is not
  forked.

`day` is **already** a heterogeneous flag-list (numerics ∪ the `last` keyword), so
widening its vocabulary is strictly a smaller change than adding a key or a block.

### Cron's `mon#1` is unavailable

The obvious cron spelling cannot be lexed. `#` is a token boundary that opens a comment
(`is_token_boundary` in `crates/config/src/lexer.rs`), so `mon#1` lexes as the word `mon`
followed by a comment to end-of-line. A hyphen is **not** a token boundary, so
`first-mon` lexes as a single `Word` and needs no lexer change at all. The syntax is
chosen by the lexer we already have.

### One spelling, hinted rejections

The spelling is one way only: lowercase word ordinal, hyphen, three-letter weekday, in
that order. `1st-mon`, `mon-first`, `first-monday`, and `first_mon` are **faults**, not
aliases — each carrying an ADR-0004 §3 "did you mean `first-mon`?" hint, as does a bare
weekday (`day mon`, the likeliest mistake given `daily`'s `days` sits one section away in
the docs).

The hint is produced by a **structural** suggester, not a raw `suggest::nearest` call:
over this vocabulary a pure edit distance maps `1st-mon` onto the *valid* `last-mon` — a
plausible-looking suggestion that is actively wrong — and cannot reach `mon-first` or
`first-monday` at all. So the token is classified by shape (halves recognized in either
order, through the numeric and full-name spellings, with `_` read as `-`), and only the
per-half typo case (`frist-mon`) delegates to `nearest`. A token matching no shape earns
**no** guess, preserving the honest-no-suggestion property `suggest.rs` documents.

---

## 3. Decided semantics (mirroring ADR-0048)

1. **Union.** `day` is a set. A month's firing days are the union of the numerics that
   exist that month, `last` if present, and each ordinal token resolved against that
   month — sorted and de-duplicated. `day 1 first-mon` on a month whose 1st *is* a Monday
   fires **once**, not twice.

2. **`last` and `last-fri` are different tokens and do not interact.** `last` is the
   month's real last day, whatever weekday it falls on; `last-fri` is the last Friday.
   The hyphen is the whole difference. This is the one genuinely confusable pair, and
   nothing in the type system can catch a user meaning one and writing the other — both
   are valid. It is called out explicitly in `docs/configuration.md` for that reason.

3. **`fifth-*` is the new `day 31`.** A fifth Monday does not occur in every month.
   ADR-0048's overshoot rule applies unchanged: accept it, emit a **load-time warning**,
   and at runtime fire **only in the months where it occurs — no clamp, no shift**.
   `first-` … `fourth-` always occur and `last-<wd>` always exists, so none of them ever
   warns.

   The warning is a **sibling** `ConfigWarning::MonthlyOrdinalOvershoot`, not a widening
   of `MonthlyDayOvershoot`: which months a `fifth-mon` skips depends on the year, so its
   fix text can name no fixed month set the way `day 31`'s `Feb/Apr/Jun/Sep/Nov` does. It
   reads "a fifth weekday does not occur in every month; those months are skipped", and
   lands on the same `validate`-only `⚠` surface the numeric one does.

4. **No catch-up.** Unchanged: wall-clock scheduled, edge-triggered, a target the host
   slept across is skipped. Runs stay serialized. (Defers to ADR-0016 §5, since amended
   for the opt-in `run_missed`, which `monthly` inherits along with the other time kinds.)

---

## 4. Explicitly *not* a `cron` kind

This is an additive widening of one existing key on one existing trigger. A general
`cron`/`schedule` trigger kind — arbitrary crontab expressions with month fields, ranges,
and steps — remains deferred, as ADR-0016 §8 and ADR-0048 §6 left it. Also out of scope:
ordinal weekdays on `daily`/`hourly`; intervals like "every second Tuesday" that do not
reset at a month boundary; and any `nth-from-last` form beyond the single `last-<wd>`
(no `second-last-fri`).

---

## 5. Implementation

`MonthlyConfig` gains an `ordinals` field beside `days`/`last`, and an
`overshoot_ordinals()` sibling to `overshoot_days()` — so the `Fifth` threshold lives
next to the `28` one and the app factory re-encodes neither the threshold nor the
canonical spelling. The engine mirrors the parsed token with its own `Nth`/`OrdinalDay`,
converted at the factory seam by an `ordinal_days()` sibling to `days_to_weekdays()` —
the same config-token → engine-type split `EventKindToken` → `EventKind` already draws.

Resolving an ordinal in month `(y, m)` needs no new date math. The 1970-01-01 epoch
`days_from_civil` counts from was a Thursday, so the weekday of `(y, m, 1)` falls out of
`(serial + 3).rem_euclid(7)`. Then `first-<wd> = 1 + ((wd - weekday_of_1st) mod 7)`,
`nth-<wd> = first + 7*(n-1)` (existing only if `≤ days_in_month`), and `last-<wd>` is the
largest such value that fits. A `fifth-*` in a month that lacks one resolves to `None` and
therefore contributes no firing day — which *is* "fire only where it occurs, no clamp, no
shift", with no special case anywhere.

`MonthlySchedule::next_gap`'s per-month day resolution is lifted into a
`fire_days(year, month)` method that unions the three token kinds before its existing
sort + dedup. That sort/dedup is the union semantics of §3.1; extracting it also gives
the union a directly assertable seam, which `next_gap` alone does not provide (it caps at
`MAX_WAIT`, so a far target and a doubled day both read as a capped, non-reaching step).

`SEARCH_MONTHS = 4` is unchanged and remains correct. The maximum gap between consecutive
months containing a fifth `<weekday>` is exactly 4, so a `fifth-*`-only schedule sitting
in the month of the occurrence that just fired falls into the existing capped 60s re-poll
until the calendar rolls forward, then finds its target inside the horizon. It is an idle
poll, not a missed fire.

| Concern | Home |
|---|---|
| Lex `first-mon` as one `Word` | `afkd-config` (no change — the hyphen is already not a boundary) |
| Parse/validate the token, expose `ordinals` + `overshoot_ordinals()`, suggest on rejection | `afkd-config` |
| `Nth`/`OrdinalDay`, `weekday_of_first`, `resolve_ordinal`, the `fire_days` union | `afkd-engine` |
| Lower `OrdinalDayToken` → `OrdinalDay`; build `MonthlyOrdinalOvershoot` | `afkd-app` |
| The `MonthlyOrdinalOvershoot` variant + its `Display`; the `⚠` filter | `afkd-config` / `afkd` (cli) |

---

## 6. Consequences

- **The calendar rung gets weekday selection.** "The first Monday", "the last Friday" are
  first-class, without a `cron` kind and without a new key.
- **Overshoot stays honest.** `fifth-mon` warns and skips, exactly as `day 31` does; afkd
  never silently shifts a fire onto a day the config did not name. `last-mon` is offered
  for the "last Monday of every month" intent, and never warns.
- **One more confusable pair.** `last` vs `last-<wd>` is documented, not diagnosable —
  both spellings are valid, so no warning can fire on either.
- **Zero change to existing configs.** `day 1 15 last` parses, schedules, and warns
  bit-for-bit as before; the ordinal set is empty and contributes nothing to the union.
- **A general `cron` is still deferred.** Unchanged from ADR-0016 §8.
