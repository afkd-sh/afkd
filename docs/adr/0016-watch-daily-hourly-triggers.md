# ADR-0016 — Three host-native triggers: `watch`, `daily`, `hourly`

Status: accepted; **implemented**. Additive — these are new trigger
kinds alongside `interval`; no existing config breaks.

> **Amended 2026-11-27 (`run_missed`):** the opt-in of the four *time* kinds is named
> `run_missed`. It makes up at most one missed run, not every one as Airflow's `catchup`
> does, and the name says so. Type, default and behaviour are unchanged. Per ADR-0069 the
> first name is removed, not aliased: a config that still writes it gets the ordinary
> unknown-setting error.

> **Amended 2026-08-19 (`run_missed`):** §5's "edge-triggered with **no catch-up**" and
> §8's deferral of "missed-fire catch-up / replay" are now **opt-in per trigger**. The
> four *time* kinds (`interval`, `daily`, `hourly`, `monthly`) take a `run_missed`
> boolean, off unless written; with it on, afkd persists the instant that service is
> next due (a new `DueJournal` port, satisfied by the app over
> `~/.local/state/afkd/due.json`) and restores it on arm; the wall-clock drive loop
> separately remembers the target each beat is waiting for, so the first beat after a
> resume notices the civil clock has passed it. An instant that fell due while afkd was
> **not running, or not awake** (a host suspended across it, with afkd itself alive
> throughout) is then made up — **exactly one** fire, whatever the gap, so
> §4's single pending slot is untouched and this is still not replay: there is no count,
> no age window, and no durable queue. The same record stops an `interval` restart
> resetting its countdown. Off is the behaviour recorded below, byte for byte, with
> nothing read or written on disk. A service *afkd itself* parked — a hand stop, a
> `stop_on_error` park, a faulted `init`, an `autostart no` seed, a retired pool copy —
> forgets its record and starts a fresh period; only afkd not running or not awake earns
> a make-up, never an instant missed while afkd was awake and busy (a queue wait spanning
> it, or a run overrunning it).
>
> **Amended 2026-08-25 (`paths` outside the service root):** §3's sketch calls the
> `paths` list "relative to service root"; an **absolute** entry has always worked and
> is used as written, whatever `work_dir` says. Four rules are pinned alongside it.
> (1) A leading `~` is a **load error**, not a literal directory: afkd expands no
> tilde, and `@{env:NAME}` ([ADR-0056](0056-env-var-references-in-config-values.md)) stays the
> one spelling for a value out of the environment — a second, key-blind expander would
> silently break the next path setting someone adds. (2) An entry may name a **file**:
> its events anchor on that file's own name (§3's glob rule stripped the whole root,
> leaving an empty string that matched nothing), so `paths "docs" "README.md"` +
> `glob "**/*.md"` does what it reads like. (3) That file is watched through its
> **parent directory**, non-recursively — an inotify watch on a file is a watch on the
> inode, which the first rename-over-temp save unlinks — and the adapter drops the
> siblings that watch necessarily sees. That is watch **scope**, not the `events`/
> `glob`/`ignore` policy §6 keeps in the engine. A file root inside an already-watched
> directory root adds no watch at all, since re-watching it non-recursively would
> downgrade the directory's recursion. (4) §9's arm-time absent-root answer stands, but
> a watch that cannot arm now **faults**: `drive` returns `Faulted` and the supervisor
> parks the service `Crashed` with the reason, per the `Trigger` contract's own "must
> not simply return `Drained`". The failure is no longer cached, so a restart retries.
>
> **Amended 2026-07-15 ([ADR-0069](0069-no-backward-compat-before-1.0.md)):** the
> filesystem trigger's keyword is now `fswatch`, not `watch` — the DSL matches the
> code's long-standing `FsWatch`/`fswatch.rs` naming, and reads unambiguously beside
> the *time* words (`interval`/`daily`/`hourly`/`monthly`). Per the no-back-compat
> rule this is a removal, not an alias: the old `watch` kind no longer parses (it
> earns a hard unknown-kind fault with a "did you mean `fswatch`?" hint). Read
> `watch` below as the keyword's former spelling; the design it records is unchanged.

**Builds on [ADR-0005](0005-agentic-runtime.md)** (the `Trigger`/`drive` seam, the
supervisor's one-thread-per-service drive loop, the `Clock` seam) and **reuses the
[ADR-0007](0007-config-dsl-revision.md)** generic-settings grammar (`trigger <kind>
{ … }`, space-lists, durations) and the **[ADR-0012](0012-service-lifecycle-hooks.md)**
`on_trigger` body verbatim. It adds **no vendor name** — like `interval`, these are
core, host-native triggers, not providers (contrast `trello`, ADR-0006).

Scope: three new trigger kinds and the two host seams the calendar/filesystem ones
need. It changes **no** existing trigger, leaves the `Trigger` trait and the
`on_trigger`/`init`/`cleanup` lifecycle untouched, and names no OS API in
`engine`/`config`.

---

## 1. Context

A service fires on exactly one `trigger` (ADR-0005). Today there are two kinds:
`interval` (engine-native, `crates/engine/src/trigger.rs`) and `trello` (a vendor
provider). Both answer the only question a trigger answers — *when does this service
fire?* — but the menu is thin:

- `interval` fires on a **monotonic gap** (`every 1h`). It cannot say "at 09:00",
  because the engine's only time source is the **monotonic** `Clock`
  (`crates/engine/src/clock.rs`: `now() -> Instant`, interruptible `wait`). There is
  deliberately no wall-clock / calendar source in the engine.
- Nothing fires on **filesystem change**. A service that should rebuild when a tree
  changes must poll on an `interval` and diff by hand.

Two real wants follow: fire on a **wall-clock schedule** (a report at 02:00; a sweep
at :15 and :45 past the hour) and fire on **filesystem activity** (rebuild when
`content/` changes). Both are *when-to-fire* policy, so both are triggers — not new
step kinds, not service keys.

The obstacle is the same SoC line the `Clock` already draws: the engine must stay
pure and fakeable, so neither new trigger may call an OS clock or an OS file-watch
API directly. Each needs a **seam** the engine calls but the adapter satisfies.

---

## 2. Decision — three engine-native trigger kinds, no vendor

`watch`, `daily`, and `hourly` are **core triggers**, registered next to
`INTERVAL_KIND` in the factory map (`crates/app/src/lib.rs`). They name no vendor and
live in `afkd-engine`, exactly as `interval` does. Each implements the existing
`Trigger` trait unchanged:

```rust
fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken);
```

So the supervisor, the lifecycle bracket (`init` → `drive` → `cleanup`, ADR-0012),
and shutdown via `StopToken` all apply to the three with zero change. What's new is
*what each `drive` waits on*, and the two seams (§5, §6) that let it wait purely.

---

## 3. Decision — the DSL surface

All three use the ADR-0007 generic-settings grammar (`reject_unknown` whitelists in
`afkd-config`, snake_case keys, space-lists, duration suffixes). The `on_trigger`
body is unchanged.

### `watch` — directory/file watcher

```
service rebuild_docs {
  root "/home/user/Projects/site"

  trigger fswatch {
    paths     "content" "assets" "config.toml"   # list; relative to service root,
                                                 # or absolute. A file entry (here
                                                 # `config.toml`) is watched through
                                                 # its directory — see the amendment.
    events    create modify delete               # default: all
    glob      "**/*.md" "**/*.scss"              # filter; default: everything, any depth
    ignore    ".git" "node_modules" "*.tmp"
    debounce  500ms                              # each event resets the window; fires once quiet
  }

  on_trigger { run_workflow build_site }
}
```

### `daily` — time of day

```
service standup_prep {
  root "/home/user/Projects/acme"

  trigger daily {
    at        "09:00" "13:30" "17:00"   # one or more wall-clock times (24h)
    days      mon tue wed thu fri        # default: every day
    timezone  "America/New_York"         # default: system local
  }

  on_trigger { run_workflow prepare_standup }
}
```

### `hourly` — minute(s) past each hour

```
service poll_inbox {
  root "/home/user/Projects/acme"

  trigger hourly {
    at        ":15" ":45"               # one or more minutes past the hour
    between   "08:00" "20:00"           # optional active window; default: all day
    days      mon tue wed thu fri        # default: every day
    timezone  "Pacific/Auckland"         # default: system local
  }

  on_trigger { run_workflow check_inbox }
}
```

Key choices:

- **`watch` has no `recursive` key.** Depth is expressed by the `glob` (`*.md` = top
  level only, `**/*.md` = any depth); a separate `recursive` would let a config
  contradict its own glob. The `glob`/`ignore` patterns are matched **relative to
  each watched `paths` root** (the longest matching root prefix, so nested watched
  roots anchor at the most specific one) — *not* the service `root`. So `*.md` means
  "top level under a watched `paths` entry", and a natural `glob "afkd"` over an
  absolute watched dir fires on that dir's direct child. An event genuinely outside
  every watched root falls back to matching its full path string.
- **One debounce, trailing.** Each event **resets** the window; the trigger fires
  once activity is quiet for `debounce`. This subsumes any separate "settle" knob: a
  burst of saves collapses to one fire.
- **`daily` and `hourly` are split, not unified.** Both are wall-clock, but `at`
  means *time-of-day* (`"09:00"`) for `daily` and *minute-past-the-hour* (`":15"`)
  for `hourly`. One kind with two `at` syntaxes would be ambiguous; two kinds read
  unambiguously and parse simply. `interval`/`daily`/`hourly` then form a clean
  ladder: relative gap → absolute clock time → absolute minute each hour.
- **`days` and `events` are flag-lists** (`mon tue …`, `create modify delete`),
  matching ADR-0007 space-lists; **`paths`/`glob`/`ignore`** are string-lists.

---

## 4. Decision — fires never overlap; at most one fire is queued behind an in-flight run

This holds for **all three** kinds (and matches `interval`, ADR-0005): a service runs
its `on_trigger` body **strictly serially**. A trigger that fires while a previous run
is still in flight does **not** start a second concurrent run. Instead the fire is
**queued**, and the queue holds **at most one** pending fire:

- **Idle → fire** starts a run immediately.
- **Fire while running** sets the single pending slot. The slot is a flag, not a
  count: it is already set, further fires during the same run are **dropped** (they
  coalesce into the one pending slot).
- **Run completes → pending slot set** clears the slot and starts exactly **one** more
  run, then re-evaluates.

So if a trigger fires 10 times during one run, the service runs **once more** after
that run finishes — not ten more. This bounds backlog to a single follow-up regardless
of how bursty the source is, and is the natural meaning of every kind here:

- **`watch`**: the debounce window (§3) already collapses a burst into one fire; this
  rule additionally collapses fires that arrive *during a run* into the single pending
  slot.
- **`daily`/`hourly`**: a run that overruns its next scheduled instant does not stack
  runs — the overrun instant becomes the one pending fire (and any further instants
  that pass before the run ends are dropped, consistent with the no-catch-up rule, §5).

This is **engine-side trigger behaviour**, not a service or step concern: it lives in
the `drive` loops (and the small shared helper they use), so no `on_trigger` body and
no provider has to reason about concurrency. There is no DSL knob for it — a single
pending slot is the one safe default, and a larger queue (a real backlog) is a
job-queue feature out of scope here (§7).

---

## 5. Decision — `daily`/`hourly` get a `WallClock` seam; they still *wait* on the monotonic `Clock`

The monotonic `Clock` (`now() -> Instant`) **stays calendar-blind** — overloading it
with civil-time concerns would muddy the one seam every existing trigger and test
depends on. Instead the engine gains a second, narrow seam:

```rust
/// Civil (wall-clock) time in a named zone — the engine's only calendar source.
pub trait WallClock {
    /// The current civil date-time in IANA zone `tz`.
    fn civil_now(&self, tz: &str) -> CivilTime;   // y/mo/d, h/m/s, weekday
}
```

- **`afkd-engine` defines the port and the schedule arithmetic** (pure): given the
  configured `at`/`days`/`between`/`timezone` and `civil_now`, compute the
  `Duration` until the next firing instant. This is testable with a fake `WallClock`
  the same way `IntervalTrigger` is testable with `FakeClock`.
- **The adapter (`afkd-system`) owns the IANA database and OS clock** that satisfy
  `civil_now` — the same SoC by which the real `Clock` lives in the adapter and bwrap
  specifics live in `afkd-bwrap`. `engine`/`config` name no tz library.
- **The wait reuses the existing monotonic `Clock::wait`.** `drive` computes the gap
  to the next target from `civil_now`, then `clock.wait(gap, stop)`. So
  stop-responsiveness and `FakeClock` determinism (ADR-0009 §8) carry over unchanged
  — only the *"what civil time is it"* question is new, and it is the one thing the
  new seam answers. (A short re-check cadence absorbs clock drift across a long gap;
  the trigger recomputes the remaining gap after each wake rather than trusting one
  large sleep.)

Firing is **edge-triggered with no catch-up**: if the host is down or asleep across a
target instant, that occurrence is **skipped**, not replayed on wake. A scheduled
trigger fires "at the time," not "for every time that passed"; replay is a different
feature (a durable job queue) and is out of scope. *Amended: see the note at the top of
this file — a trigger may now opt in to making up **one** missed instant (`run_missed`);
replay is still out of scope.*

---

## 6. Decision — `watch` gets an `FsWatch` seam; filtering and debounce are pure engine logic

Filesystem watching is effectful and OS-specific (inotify/kqueue/…), so it sits
behind a port, with **policy in the engine** and **only the raw event source in the
adapter**:

```rust
/// A filesystem event source over a set of roots — the engine's only fs-watch source.
pub trait FsWatch {
    /// Block for the next batch of raw path events, or return `Interrupted` when
    /// `stop` is signalled. Roots/recursion are fixed at construction.
    fn next_events(&self, stop: &StopToken) -> WatchOutcome;  // Events(Vec<PathEvent>) | Interrupted
}
```

- **`afkd-system` implements `FsWatch`** over a vendor watch crate, yielding raw
  `(path, kind)` events. It applies **no** glob/ignore/event filtering — it is the
  dumb source.
- **`afkd-engine` owns the filtering and debounce** (pure, fakeable): it matches
  each raw event against `events`/`glob`/`ignore`, and runs the trailing-debounce
  state machine — collapsing a burst into a single fire once the `debounce` window is
  quiet. A fake `FsWatch` that emits scripted events makes all of this unit-testable
  with no real filesystem, exactly as `FakeClock` does for time.
- **Fires obey the no-overlap, single-slot rule (§4).** Events arriving while a fire
  is in flight coalesce into the **one** pending fire after it returns; runs never
  overlap.
- **Stop is honoured at the source.** `next_events` returns `Interrupted` on
  `StopToken`, so a watching service drains promptly under shutdown (ADR-0005 /
  ADR-0009).

`debounce` is interpreted by the engine using the existing monotonic `Clock` (the
quiet-window timer), so `watch` needs **both** seams' waits but only the new
`FsWatch` source — no `WallClock`.

---

## 7. Crate placement

| Concern | Home |
|---|---|
| Parse + validate `watch`/`daily`/`hourly` settings (`reject_unknown` whitelists, `at`/`days`/`between` formats, duration/list typing) | `afkd-config` |
| The three `Trigger` structs + their `drive` loops; the no-overlap single-slot fire helper (§4); schedule arithmetic (`daily`/`hourly`); glob/ignore/event filtering + debounce state machine (`watch`); the `WallClock` and `FsWatch` **port definitions**; fakes for both | `afkd-engine` |
| `WallClock` impl (OS clock + IANA database) and `FsWatch` impl (OS file-watch) | `afkd-system` |
| Register the three kinds in the trigger factory map next to `INTERVAL_KIND` | `afkd-app` |

No vendor crate is touched; the feature names no vendor. The two new ports follow the
exact seam shape of `Clock`: defined in `engine`, satisfied in `system`, faked in
tests.

---

## 8. Deferred

- **`jitter`** — a random spread (`jitter 90s`) on `daily`/`hourly` fire times to
  avoid a thundering herd. Deferred because randomness needs its own fakeable seam
  (the engine forbids ambient RNG for the same determinism reason it forbids an
  ambient clock); the key is reserved, additive when the seam exists. Single-host
  services rarely need it.
- **A backlog deeper than one** — §4 caps the pending queue at a single fire. A real
  "run every occurrence even when slow" backlog (a counted or durable queue) is a
  job-queue feature, not a trigger setting; revisit only if a real need appears.
- **Missed-fire catch-up / replay** — §5 fixes edge-triggered, no-replay for the
  scheduled kinds; the same job-queue boundary applies. *Amended: see the note at the
  top of this file — the one-fire `run_missed` opt-in landed; replay did not.*
- **`cron`/`schedule` kind** — arbitrary calendar expressions (day-of-month, month,
  full crontab). `daily`/`hourly` cover the common cases cleanly; a general `cron`
  kind is a separate, additive trigger, not an overload of these two.
- **Initial-state options for `watch`** — e.g. "fire once on arm" or a `max_wait`
  ceiling so a never-quiet tree still fires. Add only if needed.

---

## 9. Open questions

- **DST transitions for `daily`.** A configured `at` time that is skipped (spring
  forward) or repeated (fall back) in the zone's transition needs a rule (skip / fire
  once / fire on both). Pin the rule before implementing the schedule arithmetic;
  lean toward "fire once, on the first real occurrence."
- **`watch` on `paths` that don't exist yet.** Whether a missing root is a load-time
  error, a warning, or watched-on-create. Likely: error at build if the root is
  absent at arm time (consistent with the offline `validate`, ADR-0010), since a
  watch over a non-existent tree is almost always a typo.
- **Long-gap drift granularity (§5).** The re-check cadence that absorbs drift over a
  multi-hour `daily` wait — pick a bound (e.g. cap a single `wait` at N minutes and
  recompute) that is cheap yet keeps fire time accurate across suspend/resume.
- **`FsWatch` event coalescing across rename/atomic-save.** Editors save via
  rename-over-temp; confirm the adapter normalizes this to a `modify` of the target
  rather than a `create`+`delete` pair that slips the `events` filter.

---

## 10. Consequences

- **The trigger menu becomes a ladder.** `interval` (relative gap) → `daily`
  (absolute time of day) → `hourly` (absolute minute each hour) → `watch` (filesystem
  change), all behind the one unchanged `Trigger`/`drive` seam.
- **Fires are serial and backlog-bounded by construction.** No `on_trigger` run ever
  overlaps another; a flood of fires during a run collapses to exactly one follow-up
  (§4), so no kind can stack or thrash the service.
- **Zero change to existing triggers, lifecycle, or shutdown.** `on_trigger`,
  `init`/`cleanup`, and `StopToken` drain all apply to the three for free.
- **Two new seams, same SoC as `Clock`.** `WallClock` (calendar) and `FsWatch`
  (filesystem) are defined in `engine`, satisfied in `system`, faked in tests; the
  monotonic `Clock` stays calendar-blind, and `daily`/`hourly` still *wait* on it, so
  determinism is preserved.
- **No vendor vocabulary.** Like `interval`, the three are core; `engine`/`config`
  name no OS clock, tz library, or file-watch API.
- **Cost** — three `Trigger` structs + their pure schedule/debounce/queue logic and
  fakes in `engine`; two port impls in `system`; three `reject_unknown` whitelists in
  `config`; three factory registrations in `app`. No change to the trait or to any
  existing kind.
