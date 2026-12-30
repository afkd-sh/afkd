# ADR-0078 — The `weekday` class (`first-weekday`, `last-weekday`) in `monthly`'s `day` list

Status: accepted. Additive — one new word in the weekday half of an existing key's
existing token on one existing trigger; no new key, no new block, no new trigger kind, no
new warning variant, and no existing config breaks.

**Extends [ADR-0054](0054-ordinal-weekday-monthly-days.md)** (the `<ordinal>-<weekday>`
`day` token, its structural suggester, and the `fifth-*` overshoot rule), which itself
extends [ADR-0048](0048-monthly-trigger.md). It reuses every seam those two established
and adds no dependency: the calendar arithmetic is still `days_from_civil` +
`days_in_month`, both already in `afkd-engine`.

---

## 1. Context

`monthly`'s `day` list cannot say **business day**. It takes a numeric `1..=31`, the bare
`last`, and an `<ordinal>-<weekday>` token whose weekday half is always one *named* day of
the week. So `first-mon` is expressible and "the first working day of the month" is not.

August 2026 opens on a Saturday, so `day 1` fires on a day nobody works; `first-mon` fires
on the 3rd there but on the 7th in a month opening on a Tuesday. No token, and no
combination of tokens, tracks "the first Mon–Fri day, whichever it is".

The same holds at the other end, more subtly. The last business day always *coincides*
with one of the two tokens that exist — with `last-fri` when the month ends Fri/Sat/Sun,
with `last` when it ends Mon–Thu — but **which one flips month to month**, so neither
tracks it:

```
month     1st is   day 1   first-mon   first-weekday   last-weekday   last-fri   day last
2026-05   Fri        1         4             1              29           29         31
2026-06   Mon        1         1             1              30           26         30
2026-08   Sat        1         3             3              31           28         31
2026-11   Sun        1         2             2              30           27         30
2027-02   Mon        1         1             1              26           26         28
```

ADR-0054 §4 enumerates what it deliberately left out — a general `cron` kind, ordinals on
`daily`/`hourly`, intervals that do not reset at a month boundary, `nth-from-last` beyond
`last-<wd>`. A weekday **class** is not on that list; it was never considered, so this is a
gap rather than a re-litigation. The only expression today is the workaround ADR-0048 §1
and ADR-0054 §1 both exist to remove: an `interval` poll with the calendar arithmetic
hand-rolled in the service body.

---

## 2. Decision — one new word in the weekday half

```conf
trigger monthly {
  day      first-weekday last-weekday
  at       "09:00"
  timezone "Europe/Amsterdam"
}
```

`weekday` means **any of Mon–Fri**. `first-weekday` is the earliest such day-of-month,
`second-` … `fifth-weekday` the 2nd … 5th, `last-weekday` the latest.

Everything else is unchanged: the ordinal vocabulary is still `first second third fourth
fifth last`; the grammar is still `<ordinal>-<half>`, one bare lowercase word with a
hyphen (no lexer change, and no change to the split either — the parse already cuts at the
*first* hyphen); and `day` is still a set whose firing days are the sorted, de-duplicated
union of every token.

### Why the word is `weekday`

Quartz's day-of-month field defines `W` as "the weekday (Monday–Friday) nearest the given
day" and `LW` as "last weekday of the month", so `weekday` is the established term for
exactly this class in exactly this position.

`workday`, `workingday`, `businessday`, `bizday`, the plural `weekdays`, and the two-word
`business-day` / `working-day` are **suggestion-only aliases** — never accepted, only
mapped back onto `weekday` by the "did you mean …?" hint, exactly as ADR-0054 treats
`monday` for `mon`. One spelling in, several spellings hinted.

### Why the class lives in its own const

`WEEKDAY_TOKENS` — the word list ADR-0054 deliberately *shared* rather than forked — is
also `daily`/`hourly`'s `days` vocabulary. Adding `weekday` to it would make
`daily { days weekday }` load silently, widening a vocabulary two other triggers share.
So the class is a separate `DAY_CLASS_TOKENS`, consulted only by the `monthly` `day`
parse. `daily { days weekday }` stays a fault, and `days mon tue wed thu fri` — already
exactly equivalent there — stays the spelling. A shorthand on `daily` would buy
convenience, not capability; it is a separate decision if it is ever wanted.

---

## 3. Decided semantics

1. **Union, unchanged.** A class token joins the same set the numerics, `last`, and the
   named ordinals form. On June 2026, whose 1st is a Monday, `day 1 first-mon
   first-weekday` names one day three ways and fires **once**.

2. **`last`, `last-fri` and `last-weekday` are three different tokens.** ADR-0054 §3.2
   records `last` vs `last-<wd>` as the one genuinely confusable pair nothing in the type
   system can catch; this makes it a confusable **triple**. All three spellings are valid,
   so no warning can fire on any of them — it is documented, not diagnosable, and
   `docs/configuration.md` carries the May/June 2026 contrast for that reason.

3. **The class never overshoots.** The shortest possible month is 28 days = exactly four
   weeks = exactly 20 business days, and every longer month holds at least that. So all of
   `first-` … `fifth-weekday` and `last-weekday` exist in every month of every year, and
   `fifth-weekday` is **exempt** from the `fifth-*` overshoot warning ADR-0054 §3.3
   introduced (see §5).

4. **No holidays.** `weekday` is Mon–Fri and nothing else. afkd has no calendar of
   holidays and gains none here.

5. **No catch-up.** Unchanged: wall-clock scheduled, edge-triggered, runs serialized.

---

## 4. Not in scope

- **`daily { days weekday }` / `hourly { days weekday }`** — §2 above.
- **Shifting a numeric day off a weekend** (cron's `15W`: "the 15th, or the nearest Mon–Fri
  if it lands on a weekend"). It is a modifier on a numeric day rather than an ordinal
  token, and it introduces a *shift*, which ADR-0048 and ADR-0054 both refuse ("no clamp,
  no shift").
- **A `weekend` class** (`first-weekend`, `last-weekend`). "A weekend" reads as two days,
  not one, and `first-sat` / `last-sun` already say the useful things.
- **Business days past the fifth.** The ordinal words stop at `fifth` and numerals are not
  an accepted spelling (ADR-0054 §2), so "the tenth business day" stays unexpressible.
  Widening the ordinal vocabulary is a grammar change, not this one.
- **A general `cron` kind.** Deferred, unchanged, as ADR-0016 §8, ADR-0048 §6 and
  ADR-0054 §4 all leave it.

---

## 5. Implementation

The second half of an ordinal day token stops being a bare weekday index and becomes a
two-variant enum — `DayTargetToken { Named(u8), Business }` in the config layer, mirrored
by `DayTarget { Named(Weekday), Business }` in the engine, converted at the existing
`ordinal_days()` factory seam. A sentinel (`weekday: u8 = 7`) was rejected: it leaks into a
panicking `WEEKDAY_TOKENS[…]` index and hides the new case from every `match` that thinks
it is total, where the enum makes the compiler enumerate the readers. Both enums declare
`Named` first, so the derived `Ord` keeps a named-only `day` list sorting exactly as it did
(the class sorts after its named siblings at the same ordinal).

`resolve_ordinal` is **replaced, not special-cased**. Its closed form —
`first = 1 + ((wd - weekday_of_1st) mod 7)`, `nth = first + 7*(n-1)` — is arithmetic over
*one* weekday's residue, and a class has five, so a special case would be a second
implementation of the same idea. The enumerate-and-index form (walk the month's days, keep
the ones matching the target, take the `n`-th) **subsumes** both: for a named weekday the
kept sequence is exactly the arithmetic sequence the closed form computed, so every
existing result is unchanged and ADR-0054's twelve ordinal tests are the proof of identity.
The cost goes from O(1) to O(31) per ordinal per month, inside a walk already
O(days × `at` × 4 months).

The overshoot **exemption lives in `MonthlyConfig::overshoot_ordinals()`**, beside the
`Fifth` threshold ADR-0054 put there so the app factory would re-encode neither the
threshold nor the canonical spelling. Left unedited it is the one place this change can
silently go wrong: `day fifth-weekday` would raise `MonthlyOrdinalOvershoot` for a token
that fires every month, and the warning's fix text would nudge the operator from
`fifth-weekday` onto `last-weekday` — a *different* schedule — to fix a problem that does
not exist. With the filter refined, the factory, the warning's body and fix text, and the
CLI `⚠` surface need no knowledge of the class at all.

The suggester is **extended, not replaced**, per ADR-0054 §2 (raw edit distance maps
`1st-mon` onto the *valid* `last-mon`). Teaching `weekday_word` the class word makes the
`(a, b)` / `(b, a)` swap arm, the bare-token arm and the per-half fuzzy fallback all
class-aware at once, so `first-workday`, `1st-weekday`, `weekday-first`, `first_weekday`
and a bare `weekday` are all reachable through the structure that already exists. Only the
two-word `first-business-day` needed something new — three parts after the split, so it
falls into the no-shape arm — and a pre-split phrase fold is the smallest thing that
reaches it. Searching the two vocabularies together is safe: `suggest::nearest` bounds at
two edits and takes the strict minimum, and `weekday` is four or more edits from every
entry in `WEEKDAY_TOKENS`, so neither can be dragged onto the other.

`SEARCH_MONTHS = 4` is unchanged and, for class tokens, no longer even tight: every month
holds every class ordinal, so a class-only schedule always finds its target at offset 0
or 1.

| Concern | Home |
|---|---|
| Lex `first-weekday` as one `Word` | `afkd-config` (no change — the hyphen is already not a boundary) |
| `DayTargetToken`, the class const, the parse, the overshoot exemption, the suggester | `afkd-config` |
| `DayTarget`, the generalized `resolve_ordinal` | `afkd-engine` |
| Lower `DayTargetToken` → `DayTarget` | `afkd-app` |
| The overshoot warning + its `⚠` filter | unchanged (`afkd-config` / `afkd` (cli)) |

---

## 6. Consequences

- **The calendar rung gets business days.** "The first working day of the month" is
  first-class, without a `cron` kind, a new key, or hand-rolled arithmetic in a service
  body.
- **One confusable pair becomes a confusable triple.** `last` / `last-fri` /
  `last-weekday`, documented and not diagnosable, exactly as ADR-0054 §3.2 left the pair.
- **One `fifth-*` no longer warns.** The overshoot rule gains its first exception, stated
  in both manuals so the asymmetry with `fifth-mon` is not a surprise.
- **`daily`'s `days` is untouched.** The shared weekday vocabulary did not widen, so the
  two other triggers that read it are unaffected.
- **Zero change to existing configs.** `day 1 last first-mon last-fri` parses, schedules
  and warns bit-for-bit as before; the generalized resolver returns the same day for every
  named target.
