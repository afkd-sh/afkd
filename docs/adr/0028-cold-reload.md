# ADR-0028 — Cold reload: manual config reload, restart-to-adopt

Status: accepted. 2026-06-26. A config tree is reloaded **only when the operator asks**
(`R`), validation gates the swap, and a reloaded config affects a running service
**only when that service is next (re)started** (`r`). No filesystem watching, no
debounce, no automatic reaction to edits — reload is a deliberate, interactive act.

**Supersedes** the earlier config hot-reload investigation: that spike weighed an *automatic* filesystem-watched reload; this ADR
rejects automation in favour of a manual, TUI-keyed **cold** reload, which deletes the
watcher, the debounce policy reuse, the watch-set re-derivation, and the watcher-gap /
storm failure modes the spike had to reason about.

**Amends** [ADR-0026](0026-service-control-seam.md): that ADR retains each service's spec
so a re-arm *reuses the same recipe*; cold reload changes a re-arm to bind the **current
config-of-record recipe**, and adds runtime insertion of a not-yet-seen service. **Builds
on** [ADR-0025](0025-tui-list-view.md) (revives its deferred `r` key with a new meaning),
[ADR-0026](0026-service-control-seam.md) (the per-service `Start`/`Stop` control seam this
drives), [ADR-0024](0024-interactive-tui-dashboard.md) (the read-only observer seam that
surfaces the **stale** badge), and [ADR-0010](0010-config-validation-command.md) (the offline
`validate`/`load_and_build` gate reused before any swap).

> **Reaffirmed 2026-07-16 across the [ADR-0060](0060-client-server-split-and-afkd-top.md)
> split.** When reload moved into the daemon (ADR-0060), the client briefly auto-applied a
> changed running service (stop + re-arm), and the `*` stale sigil was deleted as a lie. That
> is reverted: this ADR's contract is in force again. A reload **stages** the new recipe onto
> the running service (via a host-internal `ServiceControl::Restage`) and marks it **stale** —
> a durable per-service wire bit lighting the `*` sigil on `afkd top`, the peer of the `!`
> orphan bit — and the operator adopts it with `r`, which re-arms onto the staged recipe and
> clears the sigil. No prose below changes; the model it already describes simply holds again.

> **Amended 2026-07-23 — "a newly-added `autostart` service is armed on reload" is
> reverted.** A reload **inserts and parks**, full stop; `autostart` is read exactly once,
> by boot's `arm_all` ([ADR-0043](0043-service-autostart-property.md)). The carve-out was
> unsound because reconcile is **name-keyed**: a *rename* is indistinguishable from a remove
> plus an add, so renaming a running service orphaned the old id (still running, on its
> stashed recipe) *and* armed the new one — two live instances doing the same work, one
> under a name the config no longer mentions. The reload summary now reads
> `N added (parked)` so the operator sees the follow-up `s` rather than "nothing happened".
> The `New` row and the `R`-executes consequence below carry the restored rule.

> **Amended 2026-10-02 — the summary speaks the status line's grammar.** The reload summary
> is one of the lines `afkd top`'s status line passes through, so it now takes that line's
> grammar (`docs/tui-style.md` §1): `·` as the one separator, no parenthetical. `N added
> (parked)` reads `N added`, with no parenthetical — that a hot reload
> inserts parked is manual material (`docs/cli.md`) and the per-service log line still says
> it — and the two all-zero sentences read `Config reloaded · no changes` and `Config
> reloaded · no service changes`. A reload that puts a lane back to its declared width says
> so as a trailing clause (`· 1 queue restored to declared parallelism`). The quotes below
> are the wording of their day.

> **Amended 2026-11-20 — a reload puts every service on its new config as soon as no run is
> in flight.** A reload now acts on what it changed and what it adds, and never cuts a run
> short. A changed **running** service is sent `ServiceControl::Adopt`, which stages the new
> recipe and restarts the service on it: at once when it is idle or waiting at a lane's door
> before it has claimed anything, and otherwise the moment its run in flight ends, the run
> finishing on its old recipe with its stop token untouched. A changed **stopped** service is
> restaged and stays stopped on its new recipe. An **added** service is inserted, seeded as its
> `autostart` says and broadcast, and only then started when `autostart` is true, as boot
> starts it; with `autostart false` it stays stopped. This **reverts** the 2026-07-23
> amendment ("a reload inserts and parks"), and with it ADR-0043's "`autostart` is not
> consulted on reload". The per-service log lines now read `added service … (started)` or
> `(stopped; autostart false)`, and `config changed; restarted on it` or `restarts on it once
> its run finishes`; the summary names the waiting services, and `afkd status` and the 🕸️
> marker say which ones wait. A `stop`, a quit or an operator `r` that lands on a waiting
> restart cuts it at once; an orphan mark lets the run end and parks the service.
>
> The rename case is **accepted**, not guarded against. Reconcile is name-keyed, so renaming
> a running service orphans the old id, which keeps running on its stashed recipe, and adds
> the new one, which starts as its `autostart` says: two live instances until the operator
> stops the orphan. Any guard would be a guess, and it would park a genuine add too, which
> breaks boot parity: an added service starts as its `autostart` says, as when the daemon
> boots. The orphan is never hidden: the summary counts it (`1 orphaned`), its card carries
> the `!`, the daemon log names it, and `afkd stop` or `afkd restart` on it ends it. The rows
> and bullets below carry the new rule; the other quotes are the wording of their day.

## Context

afkd loads a config tree once at `run` and supervises the result for the process
lifetime. Changing a service today means stopping the process and starting it again —
interrupting *every* service, including unchanged ones. We want config edits to be
adoptable without a full restart.

The rejected approach (the investigation) was a *hot* reload: watch the resolved include
set, debounce filesystem events, and react automatically. That carries real cost and risk
— a vendor file-watch adapter, a debounce state machine, watch-set re-derivation when
include edges move, and a class of failure modes (missed events, partial writes, reload
storms, a fat-fingered edit silently restarting an unattended fleet). For an
interactive-TUI operator, none of that machinery earns its keep: the operator already has
a keyboard and a list view. So the design question collapses from "how do we safely react
to the filesystem" to "what does pressing a key mean."

## Decision

### Two keys, two verbs — reload is not restart

Add two keys to the ADR-0025 list view, alongside the existing `s` start / `S` stop:

- **`R` — reload config.** Re-run the offline load+build on the config root, validate the
  **whole** tree, and on success swap the in-memory **config-of-record**. On failure, keep
  the last-good config and surface the error inline. `R` **never cuts a run short.** It
  swaps the config and puts each service on it as soon as no run is in flight (the
  2026-11-20 amendment): a changed running service restarts once its run ends, an added one
  starts as its `autostart` says, and a run in flight finishes on the recipe it began with.
- **`r` — restart selected service.** Gracefully stop the selected service (which may take
  hours — it drains an in-flight fire, runs `cleanup`, ADR-0012/0026) and then start it
  again. The restarted service binds the config-of-record **as it stands when the service
  actually starts**, not as it stood when `r` was pressed.

A running service adopts new config by being restarted, and a reload now does that itself
once no run is in flight (`Adopt`); `r` remains the operator's own restart, which cuts a
waiting reload restart short. A run in flight is never changed by a reload.

### Validate-before-swap is atomic

`R` builds the entire new model off to the side via the ADR-0010 `load_and_build` core
(keeping the model rather than discarding it as `validate` does). Only after it builds
successfully does the config-of-record swap. An invalid tree is a **no-op**: the running
config-of-record is untouched and the operator sees the `ConfigError` inline. There is no
window in which a half-applied tree is the config-of-record.

### Reconciliation on `R` — what happens to the list

`R` diffs the old config-of-record against the new one **by service id**:

| Service id, on reload | List / supervisor action |
| --- | --- |
| **New** (in new tree, not before) | Inserted into the list **Stopped** and seeded as its resolved `autostart` says (`starting`, or stopped), then, once the reload's verdict is broadcast, started when `autostart` is true, in the order boot uses; one with `autostart false` stays stopped until the operator starts it with `s`. (The 2026-07-23 amendment parked every add; the 2026-11-20 one **reverts** it and accepts that a rename, a remove-plus-add to reconcile, starts the new name beside the old name's orphan.) |
| **Present in both** | Stored recipe is replaced with the new one. If its *effective definition* changed and it is running, it is sent `Adopt` and marked **stale** while a run is in flight (below): it restarts on the new recipe the moment that run ends, or at once when it has none. A stopped one stays stopped on the new recipe. |
| **Removed** (gone from new tree) but **running** | Becomes an **orphan**: it keeps running unchanged. `r` on an orphan is **stop-only** — it drains and then disappears from the list (there is no new definition to start from). |
| **Removed**, then **returns** while the orphan still runs | The returning definition **adopts** the orphan (matched by id); no duplicate is created. "Same id" means *reconfigured*, even if an operator deleted one service and authored a new one under the same name. The adopted entry keeps its running instance, and is `changed`/`stale` exactly when the returning definition drifted from the one stashed when it was orphaned (below). |

### Stale = effective-definition drift, shown as a badge

After a reload, a *running* service is **stale** when its **effective definition** differs
from the config-of-record. Effective definition is the service's own block **plus** every
shared resource it references — every `agent`, `sandbox`, `env`, etc. its steps pull in —
so editing a shared `agent` marks every service that references it stale, even if no
service block was edited. Stale is a **display hint**, not a correctness mechanism: it
tells the operator which services are waiting for a run in flight to end before they restart
on the new config. The reload itself does that restart (the 2026-11-20 amendment), and the
re-arm clears the badge. It flows out through the existing ADR-0024 observer seam — no
second seam.

The stale **badge** is running-only, but the reload **summary**'s "N changed" count is
run-state-agnostic: it counts every drifted service in `replaced ∪ adopted`, running **or**
stopped. A stopped service whose body was edited contributes to the count (the edit was
adopted) but earns no `*` badge — starting it already loads the new config, so there is
nothing waiting behind an `r`.

**Amendment — "differs" means *semantically* differs.** Every model struct carries a source
span (a `line`, sometimes a `file`) for diagnostics, and those fields once participated in
the comparison — so a comment added at the top of a file drifted every definition below it,
and the marker's only safe reading became "restart everything". Both the effective-definition
comparison and the "Config unchanged" fast path now strip spans first (`afkd_config::StripSpans`
/ `semantically_eq`), so drift answers *"does the running instance now behave differently
from the file?"* and nothing else. Two consequences: a service's **service-level `sandbox`
key** is part of its effective definition (it is sugar for an outermost `in_sandbox`, so an
edit to that policy changes the service's confinement); and an opaque setting's *spelling* was
its identity — a trigger's `every "60s"` and `every "1m"` compared unequal, because the core
is vendor-blind and only the provider knows `every` is a duration. Typed fields (an agent
`timeout`, a `sleep`) are parsed, so they compare by value. The next amendment closes that
last gap for the durations a provider is willing to declare.

**Amendment — `changed` and `stale` are different questions.** `changed` asks *does the
definition differ*: the full effective definition, compared regardless of run state, driving
the summary's count. `stale` asks *would the running instance behave differently*: the running
subset, compared against an **autostart-blind projection** of the effective definition, driving
the `*` badge. The two coincide on every field but one. `autostart`
([ADR-0043](0043-service-autostart-property.md)) is **initial-state-only** — it governs whether
a service is armed at boot and is never read by a running instance — so flipping it on a
running service is `changed` but *not* `stale`: the badge would ask for a restart that
accomplishes nothing. On a **stopped** service the flip still counts as `changed`, because it
genuinely changes what the next boot does. `stale ⊆ changed` survives the carve-out, because
the blind view is a *projection* of the definition: if it drifted, the definition drifted.

**Amendment — the orphan's definition is stashed, so a re-adopt is a comparison.** An adopted
id used to be `changed` *and* `stale` unconditionally: its old definition had left the config
with it, so there was nothing to compare the returning one against and the running instance
was presumed to predate it. A service cut and pasted back verbatim — or a file reordered —
therefore reported drift it did not have. It no longer does. An id that leaves the config
takes its effective definition with it, into a per-name stash on the config-of-record; when
it returns, adopt compares the stash against the new definition with the same full/blind
split every replaced id uses, so an `autostart` flip on a re-adopted service is `changed` but
not `stale`, exactly as it is on a replaced one. Absent a stashed definition — no baseline at
all — the conservative answer stands: `changed` and `stale`, because a false negative
silently runs an instance against an edited sandbox policy. The stash is dropped when the id
is adopted, when its instance dies, and when the id reappears while stopped, so it cannot
grow across reloads. The adopted entry is still *reported* as adopted and never carries a `*`
sigil: the drift is real, but the summary's `changed` count is the drifted-*replaced* subset.

**Amendment — an orphan's card is dropped on its *stop edge*, not at the next reload.** The
table above already promises that an orphan drained by `r` "disappears from the list", but the
`dropped` verdict that removes a card was computed **only inside a reconcile**, so the row
survived until a reload that might never come — a stopped orphan sat on the dashboard
indefinitely, inflating its group's count. The verdict is unchanged; its trigger is now two.
A stopped orphan is broadcast as `Meta::Dropped { service }` — the out-of-band twin of
`Meta::Reloaded { dropped }`, folded through the same client reducer and pruning the same
snapshot registry entry — and its stash entry is released in the same act, so the "dropped
when its instance dies" clause above is honoured *at the moment of death* and a later reload
finds nothing left to prune. Two carve-outs. A **crashed** orphan is not dropped: a crash
emits no stop edge (`service_crashed` is announced *instead of* the pause), and the card is
the only evidence the operator has of the crash — it keeps its 🪦 and its alarm, pruned at
the next reload as before. A **drain** does drop its orphans: every service's shutdown joiner
lands on the same stop edge, so an attached `afkd top` watching a daemon exit sees orphan rows
vanish while configured rows settle to `Stopped`. That is the same rule applied uniformly
rather than special-cased, and the stash it empties is process-local state about to die with
the daemon.

**Amendment — a duration's *type* is declared, not inferred.** The residual above — an opaque
`every "60s"` drifting against `every "1m"` — is a false positive: the same cadence written
two ways, marked as a change no running instance would feel. The obvious fix, *"if both scalars
parse as a duration, compare the parsed values,"* is **disqualified**: it trades a false
positive for a false negative, which is strictly worse. A Trello list literally named `1m` and
one named `60s` are different lists, and that rule would silently call them equal. Any
type-guessing over an opaque scalar is out on those grounds. The value's type has to be
**declared**, not inferred from its shape.

So each provider declares which of *its own* settings keys hold a duration — a
`&'static [&'static str]` beside the reader that consumes them (`afkd_trello::DURATION_KEYS`,
`afkd_config::INTERVAL_DURATION_KEYS`, …). The core learns only *that* a key is a duration,
never which vendor said so, through a `SettingsSchema` trait (`trigger_duration_keys(kind)` /
`worker_duration_keys(kind)`); a kind no provider registered answers `&[]` and keeps the
byte-compare. The one implementor is `BuiltinSchema` in the app's `factories` module — the same
vendor-aware place that maps `kind → factory` now also maps `kind → declared duration keys`, and
a registry census test refuses to let a registered kind skip declaring. `reconcile` and the
"Config unchanged" fast path take a `&dyn SettingsSchema` and **canonicalize** every declared
duration scalar to `<n>ms` on a clone before comparing — a projection in the family of
`StripSpans`, lossy and one-way. Because `parse_duration` accepts only whole `ms`/`s`/`m`/`h`,
`as_millis` is injective over its image: two scalars canonicalize equal iff their durations are
equal. The canonical form is **only ever compared** — never rendered (the dashboard's info view
still shows the raw `every 1m` the user wrote) and never handed to a provider.

Two residuals remain, deliberately. First, the call-site `run_agent a { worker { … } }`
**override** tree is *not* canonicalized: `variant_name` (ADR-0007 §5.1) hashes it verbatim to
mint the anonymous variant's identity, so canonicalizing one of the two notions of "the same
agent" without the other would split them. It is unreachable today — no worker declares a
duration key — and is pinned by a test. Second, a provider that declares nothing (the Claude
worker: `timeout` is a typed core field, not a setting) keeps today's behaviour, by declaration
rather than omission.

**Amendment — the effective definition folds in the process-global `runs_dir`.** The
definition above is a pure *reachability* notion: the service block plus every shared
resource it references. That left one directive nobody reaches and everybody depends on.
`runs_dir` is the central base every service's run tree hangs under (ADR-0050 §2/§6b);
relocating it changes where every one of a service's runs is written on its **next fire**,
which is exactly the question the first amendment settled drift asks — *"does the running
instance now behave differently from the file?"* — and the answer is yes, for every service
in the file. So `Config::runs_dir` is part of every service's effective definition: a
`runs_dir` edit is `changed` for all of them and `stale` for every running one. It takes
the `persist_runs` shape (read on every fire), not the `autostart` one (read once at boot),
so the second amendment's initial-state-only carve-out does not apply and the
autostart-blind projection leaves it alone by construction. Stopped services adopt the new
base on their next start; running ones are staged and adopt it on the operator's restart, as
any other drift.

Its sibling process-globals deliberately stay **out**. `bind` is the wiring layer's: the
socket host binds the endpoint once at startup and owns the accept loop and every attached
session, so re-binding a live listener under them is a lifecycle change, not a definition
change — a `bind` edit therefore earns a *restart notice* on reload (one detail line, on the
operator's stderr and in the daemon log) rather than drift. `top` is the *client's* own
endpoint, read by `afkd top` at its own startup, as the keymap is. The asymmetry is a
decision, not an omission, and this is where a reader should find it.

The takeaway for a reader of the first paragraph: "effective definition" is no longer "the
service's block plus what it reaches". It is that **plus the process-global directives a run
reads on every fire**, of which `runs_dir` is the only one today.

**Amendment — the fast path asks a second question: does the *card* change?** Two sentences
above pair drift with the "Config unchanged" fast path as one comparison: the first amendment
says both strip spans first, and the duration amendment says both canonicalize declared
durations. Both pairings have now come apart, deliberately. Drift stays span-, duration- and
cosmetics-blind — a re-wording must never restage a recipe or raise a 🕸️, and that is
exactly what those projections buy. The fast path is not, because the card the operator is
looking at is part of what a reload has to get right: a `description` `StripSpans` zeroes,
and a cadence the schema canonicalizes (`every 1m` rewritten `every 60s`), both mean the same
thing to the engine and paint a different dashboard. A reload that took the fast path on them changed the
file, changed nothing the operator could see, and reported "no changes" — three ways wrong.

So the fast path is now two questions: `behaves_the_same` **and** an empty wire-metadata diff
(the trigger label/detail, `confined`, `group`, `description` and `queue` a card renders,
built through the same path the attach snapshot uses). A cosmetic-only edit falls through to the
applied arm, where every reconcile verdict is still empty — nothing staged, nothing stale,
no pool disturbed — but the config-of-record swaps and the fresh cards reach every attached
client and the snapshot a late attach reads. The summary's `changed` count is correspondingly
the reconcile verdict **unioned with** that diff, so it counts what the operator can see; the
per-service detail lines keep the two apart (`config changed; staged (restart to adopt)`
versus `display changed; applied (no restart needed)`).

One consequence for the all-zero summary. "Nothing happened" and "nothing happened *to a
service*" are different facts, and the applied arm can now reach the second: a `top { … }`
block, a `bind` endpoint, an unreferenced agent — an edit no service's effective definition
reaches — swaps the config-of-record and drifts nobody. That reload reads `Config reloaded
(no service changes)`; only the fast path, which swapped nothing at all, reads `Config
reloaded (no changes)`.

### Config binds at start, not at keypress

Because a graceful stop's join is off-loaded and `Start` re-arms only from a *fully*
`Stopped` state (ADR-0026), `r` is necessarily **deferred**: flip the stop, wait for the
`Stopping → Stopped` edge, then `Start` from the current config-of-record recipe. A long
drain followed by another `R` therefore restarts against the **newest** config — consistent
with "a service adopts config when it starts." There is no config snapshot held across the
drain.

### Pressing a control on a draining service is ignored

A second `r`/`S` on an already-`Stopping` service is a no-op — this is the existing
ADR-0026 guard (`Stop` on `Stopping`/`Stopped`, `Start` on non-`Stopped`, are no-ops). No
queue, no escalation.

### No per-service force-stop (explicitly deferred)

A graceful stop can take hours and there is **no** "kill this one drain now" control. The
only force path remains the global ADR-0026 second-interrupt `kill_all`, which kills every
child. A per-service force-stop is a recognized future option, deliberately **out of scope**
here.

### Interactive-only — no headless reload

Cold reload is a TUI operator affordance and has **no** non-interactive form. A headless
`run` stays static for its lifetime; there is no signal-driven or flag-driven reload. (A
`SIGHUP`-style reload could be added later without disturbing this design — it would reuse
the same config-of-record swap.)

## What changes in the engine

The keys are cheap; the engine cost is that cold reload **mutates the supervised set and
its recipes at runtime**, which ADR-0026 freezes. The supervisor gains exactly two new
primitives; everything else (drain, off-loaded stop, no-op guards, the observer seam) is
already there:

1. **Insert a Stopped service at runtime** — for a newly-added service, park a `Stopped`
   entry carrying its arm-recipe so a later `s` can start it. (ADR-0026's controls only act
   on entries that exist at arm time.)
2. **Re-arm from a supplied recipe** — a re-arm binds the current config-of-record recipe
   rather than the *retained* one. This is the **amendment to ADR-0026**'s "retain the spec
   … a re-arm reuses the same recipe" decision: the spec is still retained, but a reload may
   *replace* it, and a restart re-arms from whatever recipe is current at the `Stopping →
   Stopped` edge.

The config-of-record, the reconcile diff, the orphan/adopt/stale bookkeeping, and the
effective-definition comparison all live in **app/TUI**, over the supervisor's
id-addressed service set. The supervisor stays OS-free and knows nothing of "config of
record."

## Consequences

- **The whole watcher subsystem is unbuilt.** No `notify` config-tree adapter, no debounce
  reuse, no watch-set re-derivation, no watcher-gap/storm failure modes. Reload is one
  `load_and_build` per keypress.
- **The reload is the scheduler, and never cuts a run.** A saved config reaches every
  service as soon as its run in flight ends: a changed running service restarts on it, a
  changed stopped one stays stopped on it, and nothing stops or restarts a run behind its
  back. The stale badge says which services wait, and the operator's `r` still restarts one
  at once.
- **`R` starts what it adds, as boot does.** A newly-added service starts as its `autostart`
  says, after the reload's verdict is broadcast, and one with `autostart false` stays
  stopped until `s`. (The 2026-07-23 amendment parked every add; the 2026-11-20 one reverts
  it.) The accepted tradeoff is the rename: reconcile is name-keyed, so a **rename** is a
  remove plus an add, the old id orphans and keeps running, and the new id starts beside it,
  two live instances until the operator stops the orphan. A guard would be a guess that also
  parks a genuine add, so it is not made; the orphan is counted in the summary, tagged on
  its card and named in the daemon log.
- **A re-arm is no longer recipe-stable.** Code relying on ADR-0026's "same recipe on
  re-arm" must account for a recipe that a reload can replace between stop and start.
- **Orphans are a real state.** A removed-but-running service has no backing definition;
  the list must render it, and `r` on it means stop-and-drop, not restart.
- **No rescue for a stuck drain.** Without per-service force-stop, a service that refuses to
  drain can only be cleared by the global forced shutdown (quit twice). Accepted for now.

## Phasing

- **Phase 1.** `R` reload + atomic validate-swap; reconcile (add-as-stopped / orphan /
  adopt); `r` restart binding-at-start; **stale badge** via the observer seam; the two new
  supervisor primitives.
- **Later (not scoped here).** Per-service force-stop; a non-interactive reload trigger
  (`SIGHUP`); richer reload status surfacing.

**Addendum (2026-07-15):** the reconcile path is now reachable **from the DSL** via the
nullary self-control verb `afkd_reload` (beside `afkd_quit`, [ADR-0052](0052-per-service-lifecycle-steps.md)).
It enqueues onto the same coalescing reload channel a `SIGHUP` / the wire `reload` feed,
and the daemon applies it between fires — so a run that edits its own config can adopt the
change in place, without the drain-and-bounce of `afkd_quit`/`afkd_restart`. No new reload
machinery: the verb is a thin adapter onto this decision's reconcile + verdict broadcast.

## Relates / builds on

- [ADR-0026](0026-service-control-seam.md) — the per-service control seam this drives;
  **amended** (re-arm binds the current recipe, runtime insertion added).
- [ADR-0025](0025-tui-list-view.md) — revives its deferred `r` key with a new meaning
  ("restart selected"), alongside `s`/`S`.
- [ADR-0024](0024-interactive-tui-dashboard.md) — the observer seam the **stale** badge
  flows through.
- [ADR-0012](0012-service-lifecycle-hooks.md) — the `init → drive → cleanup` lifecycle a
  restart replays.
- [ADR-0010](0010-config-validation-command.md) — the offline `load_and_build` gate reused
  validate-before-swap.
- The earlier hot-reload investigation — the prior art this decision **supersedes**.
