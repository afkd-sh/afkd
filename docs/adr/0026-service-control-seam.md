# ADR-0026 — Service-control seam: per-service start/stop at runtime

Status: accepted. 2026-06-25. Introduces a **second engine seam** — the write-side
mirror of ADR-0024's read-only `Reporter` — that lets the front-end **start** or
**stop** an *individual* service while the supervisor runs. OS-free and vendor-blind:
a plain trait plus a control channel into the supervisor, no TTY/process vocabulary.

**Builds on** [ADR-0024](0024-interactive-tui-dashboard.md) (the observer seam, whose
dormant `service_paused` this finally drives, and `run -i`'s background-supervisor /
main-thread-shell split), [ADR-0012](0012-service-lifecycle-hooks.md) (the
`init → arm → drive → cleanup` lifecycle a start/stop replays), and
[ADR-0009](0009-parallel-and-sleep-steps.md) (the cooperative `StopToken` a stop
flips). Drives the `s`/`S` keys and `stop`/`exiting` badges of
[ADR-0025](0025-tui-list-view.md).

## Context

ADR-0024 deferred `[p] pause all` / `[s] restart svc` explicitly: both need a
**supervisor control surface that does not exist**. The supervisor today runs one OS
thread per service, **consumes** each service's spec when it arms the thread, and has
exactly one runtime control — the global interrupt, which flips *all* `StopToken`s
uniformly on the first interrupt (`supervisor.rs:242`). There is no way to stop one
service and leave the rest running, nor to bring one back.

So the gap is a per-service runtime control: stop *this* one (drain, clean up, park),
start *this* one (init, re-arm) — without touching the others, and without a second
shutdown mechanism competing with the existing one.

## Decision

### A control seam — the mirror of the observer

Introduce a write-side seam that is the **mirror image** of the read-only `Reporter`.
Where `Reporter` carries events *out* of the supervisor, this carries commands *in*:

- A plain `enum ServiceControl { Start(name), Stop(name) }` — names a service, names no
  OS or process concept (symmetric with the vendor-blind `Reporter`).
- A **control channel** into the supervisor (a receiver the supervisor owns; the
  front-end holds the sender). The supervisor's `Supervisor::run` main loop
  (`supervisor.rs:170`) **selects** over `{ interrupt signal, control message, drained }`
  instead of only blocking on the interrupt.

The seam is OS-free: like `with_reporter`, the channel is optional and defaults to a
never-firing source, so the headless `run` path is byte-for-byte unchanged.

### Retain the spec — a service must be re-armable

Today the supervisor consumes a service's spec when it arms. For start/stop the
supervisor must **retain** each service's spec — its trigger, runner, `init`/`cleanup`
step lists, and base `RunContext` — so a stopped service can be **re-armed** rather than
rebuilt. This is the load-bearing structural change: the supervisor holds the recipe,
not just the running thread.

### Stop = drain → cleanup → park

`Stop(name)`:

1. flip **that service's** `StopToken` (the per-service token already exists,
   `supervisor.rs:62`) — *only* that one, not the global broadcast;
2. **drain** the in-flight fire gracefully (the cooperative stop the body already
   honors);
3. run the service's **`cleanup`** block (the ADR-0012 hook, here under the just-flipped
   token, exactly as on shutdown);
4. state → **Stopped**; the thread joins / parks.

**Amendment (2026-10-02) — a stop drains through the wind-down level.** Since the
`StopToken` carries two levels (230ba25d: a wind-down that takes no new work, and a cancel
that the evaluator faults on before every statement), `Stop` and `Restart` **wind the token
down** instead of cancelling it, exactly as the graceful quit does. Step 1's "flip" now
means wind down: the fire in flight runs every statement to its end and decides its own
outcome, its `sleep`s and `daemon.*` waits return early, no further attempt, round, poll or
claim starts, and `cleanup` (`on_stop`) runs every statement under the wound-down token.
`Stopping` and `Restarting` keep the token so the cancel level stays reachable from exactly
one control: `Force` (`afkd stop --abandon`) cancels it **before** it SIGKILLs the run's
groups, so the leaked thread faults at its next statement instead of carrying on with the
rest of the fire. The only other cancel is `parallel`'s fail-fast on its own branch child; a
force quit still `kill_all`s. Before this a plain stop cancelled, so a fire whose agent had
already landed its work was recorded as failed at its next statement, and a v2
`on_stop` faulted at its first.

### Start = re-run init → re-arm

`Start(name)`:

1. re-run the service's **`init`** block — **Decision: Start RE-RUNS `init`**, symmetric
   with first boot, so a service that sets up scratch/links on init gets the same setup
   on restart;
2. re-arm the trigger on a **fresh thread** with a **fresh `StopToken`**.

(An init fault on start lands the service in `down` just as on first boot — ADR-0024's
§2c rule.)

### Badges flow through the existing event path

The engine reports the state change through the **existing** observer seam — it calls
the dormant `service_paused` (`report.rs:33`, defined since ADR-0024 expressly for "a
future control seam", which this is) plus the lifecycle events, so the front-end's badge
reflects **Stopped** via the *normal* `ServiceEvent` fold — no out-of-band UI poke. This
is what lights up the `stop`/`exiting` badges of [ADR-0025](0025-tui-list-view.md).

### Key gating in the TUI

> **Reversed** by the [2026-08-12 amendment](#amendment-2026-08-12--key-gating-renders-it-does-not-compose):
> an inapplicable control key is now **dimmed**, not omitted.

`s` / `S` are enabled per the **selected service's current state** (shown only when
applicable; omitted otherwise):

- `s` **start** — only when the service is **stopped** or **ERR**.
- `S` **stop** — only when the service is **idle** or **busy**.

A single gating function reads the selected row's badge; there is no separate "is this
key live" flag to drift.

### Quit reuses the existing shutdown machine — no parallel mechanism

Quit is **not** a control message. It maps onto the **existing**
`Running → Graceful → Forced` state machine (`supervisor.rs:75`) and the `InterruptInbox`:

- **`q`** → the **first** interrupt → `Graceful`: every service goes **exiting**, drains
  its in-flight fire, runs `cleanup` (the uniform broadcast at `supervisor.rs:242`).
- **`Q`** → the **second** interrupt → `Forced`: `kill_all`, so no child outlives the
  parent.

This is deliberate: per-service stop/start is the **new** seam; global quit **reuses**
the one shutdown mechanism ADR-0024 already routes `q` through (one shutdown path, not
two). The control channel never duplicates the `StopToken` broadcast.

**Amendment (2026-06-27) — per-service stop progress during the drain.** The mechanism
and timing above are unchanged: the first interrupt still broadcasts the graceful stop,
and the process still exits only once **every** drained thread has joined. What changes
is the *reporting*: instead of one aggregate "all joined" event, the drain now flips each
still-running service's token, off-loads its join to a **per-service** joiner thread, and
emits `service_paused(true)` for that one service as its thread (and `cleanup`) finishes —
the same per-service settle the off-loaded control-`Stop` path already uses. So the TUI
shows **honest per-card progress** rather than a uniform `exiting` overlay: an idle
service settles to `stopped` promptly (independent of the slowest card), while a busy
service sits in `stopping` until its in-flight fire drains, then flips to `stopped`.
Completion is keyed to the set of services whose running handle the drain actually took,
so a `Stopping`/`Stopped` service (or a stray late `Stopped` from a pre-quit detached
control-`Stop` joiner) neither blocks the drain nor double-settles. This **supersedes**
the prior render-overlay-only decision for the quit frame (see the amended *Quitting
target frame* below); the second-interrupt `kill_all` escalation and the headless
behavior (no reporter attached, so the emission is a no-op) are unchanged. (Its "an idle
service settles to `stopped` promptly" is superseded by the 2026-10-07 amendment below: a
quit now stops services in bands by run time, slowest first.)

**Amendment (2026-07-04) — the graceful drain waits for `Stopping` services too.** The
2026-06-27 rule that a service already `Stopping` at the first interrupt "neither blocks
the drain nor double-settles" was too strong on the *blocks* half: it let a single `q`
exit while an in-flight control-`Stop` was still draining. Corrected rule: a service
that is `Stopping` when the graceful drain begins **is** waited on — it is adopted into
the completion set by name with its `report`, and its dispatch-time detached joiner
delivers the terminal `Stopped` on the shared channel, so `q` never exits while a stop is
in flight and the service still settles its card exactly once. Only a genuinely
`Stopped`/absent service contributes nothing (and a `Stopped` for a name the drain does
not track is still ignored, no double-settle). The second-interrupt `kill_all`
escalation is unchanged: adopting `Stopping` services adds only a map entry, so the loop
stays in `rx.recv()` and a second interrupt still forces the kill (P0-A).

**Amendment (2026-07-14) — the drain is no longer cancellable or force-able from any TUI
surface.** The original *Key gating* and *Quitting target frame* below described a
force-confirm modal (`q`,`q`,`y`) and an `a` abort escape hatch, built for the in-process
ADR-0024 dashboard where the TUI owned the supervisor. ADR-0060 [D3] removed `afkd -i` and
left `afkd top`, a client over a socket, and those affordances never crossed the split: the
client's `q` **detaches** it (the daemon keeps running), and neither the modal nor the abort
could ever reach the daemon's drain. So they are removed end to end — the
`Control::ForceConfirmed`/`ForceCancelled`/`AbortQuit` verbs, the `AbortShutdown` wire
command and `ServiceControl` variant, the `DrainOutcome::Aborted` outcome (the enum collapses
onto `Shutdown`), and the `[q] force-kill`/`[a] abort` footer tail. **What survives:** the
**signal-level** force — a second OS `SIGINT`/`SIGTERM` to a draining daemon still escalates
to `kill_all` and exit 130 (the *Quit reuses the existing shutdown machine* mechanism above,
unchanged) — and the ADR-0037 step-`timeout` escalation ladder. There is **no abort**: a
graceful drain always ends the run. The `[Q] force-quit` diagram and the force/abort prose
below stay as history.

**Amendment (2026-07-14) — a cooperative stop is unbounded; only systemd bounds a stop.**
The supervisor once enforced a `STOP_JOIN_GRACE` (300s) on an off-loaded stop's join: past
it, `escalate_overdue_stops` abandoned the join (leaked the thread), force-settled the card
`Stopped`, and resolved any `wait true` waiter `Undelivered`. That deadline was removed. A
**cooperative** stop does not interrupt a fire — it flips the token and the service finishes
what it is doing, and for an agent service "what it is doing" is a Claude run with no upper
bound (12–60 min is normal). So 300s never caught a wedge; it guillotined *healthy*
operation, and did so by the worst available act — marking a card `Stopped` while its thread
kept running and mutating the work dir, and returning `afkd_stop … { wait true }` early. The
uncommitted work of a fire reaped that way could be folded into a later change's commit.

The supervisor now enforces **no** join deadline: a control-`Stop`, an `afkd_stop`, and a
graceful drain each wait for the in-flight fire to finish however long it takes, because
abandoning a live thread and lying `Stopped` is strictly worse than waiting. Both phase loops
block indefinitely in `rx.recv()`; `Stopping`/`Restarting` shed their `since` anchor (it only
fed the deleted deadline). The **only** stop bound in the whole system is `TimeoutStopSec`
in the systemd unit (the suggested unit in
[ADR-0058](0058-headless-run-and-daemon-hardening.md) is canonical —
`TimeoutStopSec=infinity`, so numbers are not restated here), which governs an
**external** stop only (`systemctl stop`/`restart`, host shutdown): systemd SIGTERMs
afkd, waits, then SIGKILLs the *whole process* — honest, because a killed process
mutates nothing more. It does not govern `afkd_quit`, a self-exit systemd cannot
time-limit. What it once *did* bound, however, was the **restart that follows** such a
self-exit: systemd will not relaunch a unit until its cgroup is empty, so a straggler the
exiting daemon left behind (an orphaned tool, say) held the restart in `stop-sigterm` until
`TimeoutStopSec` elapsed and SIGKILL swept the cgroup, a window of minutes in which afkd did
not come back. The empty-cgroup guarantee
([ADR-0058](0058-headless-run-and-daemon-hardening.md), layer C) removes that: a
`--managed` daemon SIGKILLs every other member of its own cgroup as its last act, so the
restart is ~`RestartSec` regardless of what leaked mid-session. Since ADR-0058's amendment
of 2026-12-18 that holds by construction instead: what a run leaks is in its own systemd
scope, never in the unit's cgroup, and the sweep and `--managed` are gone.

The named consequence: **a genuinely wedged service now pins `Stopping` forever and hangs a
drain forever.** That is the accepted trade — the supervisor cannot tell a wedge from a long
agent run, and the old "safety net" recovered nothing (it leaked the thread and lied). The
recovery for a wedge is an **operator decision**, not an automatic guess: the manual
force-abandon (`x`, then `x` again to confirm; see the amendment below). So the automatic
abandon goes; the manual abandon arrives — the wedge case is not forgotten.

**Amendment (2026-07-14) — a control-`Stop` announces its own `Running → Stopping`.** The
`Stopping` badge is **engine-sourced**, not front-end-owned. A control-`Stop` (the operator
`S`/`x` seam **and** the DSL `afkd_stop` step) now emits `service_stopping()` at the token
flip in `dispatch_control` — exactly as the graceful drain announces its own `Running →
Stopping` in `drain_or_force`. The front-end's *optimistic* `Stopping` edge (minted the instant
the operator presses the key, before the wire round-trip) is a **latency hide**, not the source
of truth: the engine's announcement is authoritative, and on the operator path the two fold
idempotently onto the same badge (the client's card is already `Stopping` and stays so). This
matters because the DSL `afkd_stop` path has **no client** to paint an optimistic edge — before
this, an `afkd_stop` on a slow-draining service showed `Running → (nothing) → Stopped`, the
`Stopping` window invisible for the whole drain. The `Restarting` arm's downgrade to `Stopping`
(cancelling a pending re-arm) announces on the same edge; the already-`Stopping` arm (a second
stop joining an in-flight one) stays silent — not a transition, so no re-announce.

**Amendment (2026-09-06) — every operator lifecycle transition owes the coarse state a
producer.** The rule above generalises, because `afkd top` is a *client*: a fresh attach
rebuilds its whole board from `Meta::Snapshot`'s per-service coarse `state` string, so a
transition the daemon never folded into that string **does not exist** for a reconnecting
client, however plainly the client that pressed the key is showing it. The coarse state a
reconnect seeds from is therefore the contract, and the two remaining operator keys get their
producers:

- **`r` (restart) announces its drain.** The `Restart`/`Running` arm calls
  `service_stopping()` immediately after `stop.stop()`, exactly as `Stop`'s does, so the
  snapshot reads `stopping` for the whole drain instead of the pre-restart state. The badge
  reused is `Stopping`, not a minted `Restarting`: the client's optimistic edge for `r` is
  already `ServiceEvent::Stopping` and the graceful drain already downgrades a `Restarting`
  entry onto `Stopping`, so a new badge would buy a wire state, a hue and its own gating rules
  for no operator gain.
- **`s` (start) holds `Starting` for the whole of `init`.** `rearm` emits
  `service_paused(false)` *before* it spawns the thread, and `service_armed` only after `init`
  succeeds — the engine had the shape right and the folds collapsed it, mapping
  `paused == false` to `armed`/`idle`. They now fold it to `starting`, on the wire seed, in the
  status file and on the client's card alike, so a service eight seconds into a blocking `init`
  no longer reports as parked-armed on every surface.

This **reverses** the closing sentence of the 2026-07-14 amendment: the `Restarting` arm's
downgrade to `Stopping` no longer announces. The announcement moved *up*, to the token flip
that creates the `Restarting` entry in the first place — and since that arm is the only route
into `Restarting`, the card already reads `Stopping` when a `Stop` downgrades it, so an emit
there would be precisely the re-announce the already-`Stopping` arm beside it refuses.

One consequence outside the TUI: with the restart answering synchronously, `afkd restart` on a
*live* service is **`Admission::Prompt`** like a `stop` rather than `Drains`, so a daemon that
never answers now fails at the accept deadline instead of printing an in-flight line for work
that never started. The settle edge is unchanged, so a restart whose re-arm outlives the wait
still prints `restarting - not armed yet` at exit 0. A restart that *joins* an in-flight one
keeps the drain cell instead — that arm only extends the waiters, and now that the drain reads
`stopping` it is the joining `stop`'s twin: silent, and so held to no accept deadline.

None of this widens the **event** vocabulary: `Badge::Starting`/`Badge::Stopping` remain
app-synthesized extras that are deliberately not on the wire (`proto.rs`). Only the coarse
state string's producer set moves, and it already carried both words.

**Amendment (2026-10-06) — a quit holds every service up until no run is in flight.**
*Superseded by the 2026-10-07 amendment below; kept as history.* The
2026-06-27 per-card settle had a cost nobody weighed: winding a service down meant both "take
no new work" and, once idle, "leave the trigger loop and run `on_stop`", so every idle service
ran its `on_stop` within milliseconds of the quit while the daemon then waited, unbounded, for
the slowest run in flight. For a service whose `on_stop` tears down something it keeps alive
outside afkd, that order is backwards. Take a service that launches a long-lived process
detached from `on_start` and kills it from `on_stop` (the [ADR-0040](0040-detached-run-cmd.md)
teardown pattern): a self-update's quit stops it at once and then waits behind the longest run
in flight, so the process is down for an hour for a restart that takes ten seconds.

A graceful quit now has **two phases**:

1. **Hold.** The drain *holds* each running service's token (`StopToken::hold`): the same
   wind-down — no trigger fires, nothing is claimed, a fresh run is refused, every run in flight
   carries on to its end and its interruptible waits return early — plus an instruction to the
   service thread to park before `on_stop` (`StopToken::park_while_held`). A service with
   nothing in flight parks at once and tells the drain so; one whose run (or `on_start`) is
   still going parks when it ends. No service runs `on_stop` and no service thread exits. A
   service adopted from an earlier control (`Stopping`, a downgraded `Restarting`, `Crashing`)
   may still be finishing a run, so it blocks the phase until it has settled.
2. **Stop.** Once nothing blocks, the drain releases every parked service together: each runs
   its `on_stop` and settles `stopped` as before, and the drain ends graceful once all have
   settled. With nothing in flight at the quit, phase 1 is empty and the quit exits as fast as
   it did.

The rule is uniform — there is no long-lived marker on a service. Holding an idle service that
keeps nothing alive costs nothing: it only moves its `on_stop` from the start of the drain to
the end. The hold is the token's own third state rather than a separate gate because the
per-service token is already the one object the supervisor and the service thread share, and
only the drain ever sets it, so a service stop or restart (`top`'s keys, `afkd stop`,
`afkd_stop`) keeps its own order — wind down, then `on_stop` as soon as its own run ends.

**Dashboard.** A held service with a run in flight at the quit (it has a token in
`ActiveRuns`) is announced `stopping` at once, as before. A held idle one keeps the state it
had — it really is still up — and is announced `stopping` when phase 2 releases it, then
`stopped` as its `on_stop` finishes. The quitting header keeps counting what is in flight.

**Force.** A second interrupt in either phase is still the force quit: `kill_all`, exit 130.
The drain also cancels every token it held, so a service still parked in phase 1 wakes and
exits **without** its `on_stop`; the `kill_all` has already reaped its detached children
(ADR-0040 §5), so nothing outlives the daemon. A service already released into `on_stop` is
cancelled at its next statement, as any force cuts `on_stop` short.

**Unchanged.** Controls arriving during the drain are still dropped and their waiters released
`Undelivered`, so an `on_stop` that stops another service cannot wedge the quit; a pending
restart is still downgraded so nothing re-arms; the drain still raises no due-record clear, so
catch-up after the restart is the same; an `afkd_quit`'s restart intent rides the drain out as
before; and every quit path — a signal, `systemctl stop`, `afkd_quit` — crosses this one drain.

**Amendment (2026-10-07) — a quit stops services in bands by run time, slowest first.** This
supersedes the 2026-10-06 hold. A held service starts nothing, yet the dashboard kept showing it
`idle` with `Next Run 0s` and its lanes `Held 0`, so nothing on screen was true. When a
build runs the update itself, the quit waits on the very build that fired it, for an hour or
more, and nothing is started anywhere in that time. The rule: a quit may only change the **order** services stop in, and every
state it shows must be true.

*Run times.* At the quit the daemon looks up each running service's typical run time from what it
already has; nothing new is stored. A service that keeps its run records (`keep_runs always`, the
default) uses the **median** of its newest 10 finished runs — the run dirs `afkd runs` lists — so
one three-hour build or a crash after three seconds does not drag it; with no finished run on disk
it falls back to its last run time in memory (the `run 36s` `afkd status` shows). A `keep_runs
on_fail` service keeps only its failures on disk, so it uses its last run in memory alone. A
service with no time at all — new, or not run since the daemon started — counts as the slowest.
An `instances N`/`auto` family is one unit: the slowest time its members know, so every copy stops
in the same stage and a control naming the family is served or refused for all of it.

*Bands.* The units are sorted into bands that grow toward the slow end, because every extra band
adds one more wait and the short services can all go together at the end. Empty bands are skipped:

| band | typical run time                       |
|------|----------------------------------------|
| 1    | over 2 h, or unknown                   |
| 2    | 30 min to 2 h, both ends included      |
| 3    | 5 min up to, not including, 30 min     |
| 4    | under 5 min                            |

*Stop, wait, then the next.* Every service in the slowest band is stopped exactly the way `afkd
stop` stops one service: it claims nothing new, mints no copy, fires no trigger, lets its run in
flight finish, and runs its `on_stop`, showing `stopping` and then `stopped`. Once every service
in the band shows `stopped`, the next band is stopped the same way. Meanwhile every service in a
later band works exactly as if no quit were pending, with its real state and its real Next Run; a
run in flight is never cut, and one that runs far past its typical time only delays the next band.
The daemon log names each stage as it begins — `quit: stopping over 2h - webshop.develop.0, …` — so
the journal says what the quit is waiting on.

*Last.* A service that keeps a detached process alive — the [ADR-0040](0040-detached-run-cmd.md)
pattern, such as a bot it keeps running — is taken out of the bands and stopped only after every
band, whatever its time. "Keeps a detached process alive" is read from the process groups the daemon
already tracks for `kill_all`, each detached launch attributed to the service whose body made it,
probed once at the quit. Then the daemon exits 0. With nothing in flight every band stops at once,
one after another, so such a quit still exits promptly.

*Controls during the quit.* A control aimed at a service whose band has not been reached is served
as usual: `run`, `stop`, `start`, `restart`, and a lane's width (`afkd queue`, `top`'s `+`/`-`,
`daemon.set_capacity`). A `start`, `run` or `restart` of a service whose band is stopping or has
stopped — or of one that was not running at the quit — is **refused**, never dropped: a waiting
caller hears `Refused` (`afkd <verb>: The daemon is shutting down`, a `daemon.Error` in a v2 body,
the flashed reason in `top`), and a fire-and-forget one leaves a line on the target's log and on
the daemon log. `stop` and force-stop are always served. A `reload` is refused on every path — the
restart reads the config anyway: `afkd reload` and `top`'s reload key get the host's `Meta::Error`,
a body's `daemon.reload()` returns a `daemon.Error` instead of queuing, and a SIGHUP is refused in
the daemon log. Once every band has stopped, `stop` and force-stop are still served (a stop
the quit adopted outside its bands can still be forced), and every other control is dropped, its
waiter released `Undelivered`, so an `on_stop` waiting on one cannot wedge the quit.

*Autoscale stays frozen for the whole quit.* An `instances auto` pool in a later band keeps the
copies it has and neither grows nor shrinks until the restart — the one way a later band does not
work exactly as if no quit were pending. Its states stay true; minting copies the restart rebuilds
anyway is not worth ordering.

*Interrupts.* An interrupt carries its kind. A signal (SIGINT, SIGTERM, `systemctl stop`) or a
graceful request (`daemon.quit()`, a self-update, the nightly update) begins the quit. A second
graceful request during the quit changes nothing; a second **signal** at any point is still the
force quit: `kill_all` reaps detached children and the daemon exits 130.

*Unchanged.* A per-service stop or restart outside a quit; a pending restart is still downgraded so
nothing re-arms; the drain still clears no due record, so catch-up after the restart works as it
did; and the quit still exits 0 so the process manager relaunches the daemon.

### Quitting target frame

The all-services-draining state, 74-col aligned. Per the amendments above, each row reads
its **real** per-service state rather than a uniform `◓ exit`. Here `deploy_stage` (typical run
over 2 h) is in the band being stopped: its in-flight fire is finishing (`stopping`, elapsed still
ticking). The others are in later bands, so they still work as usual and show their real state
and their real next run. Once `deploy_stage` shows `stopped`, the next band is stopped:

```
┌─ afkd ───────────── ◓ quitting · draining 1 in-flight · up 3d 04:12 ─┐
│  #   state      service     trigger         runs     history  when     │
│ ────────────────────────────────────────────────────────────────────── │
│   1  ◓ stopping deploy_stage none            142 ✗4   ▁▂▃▅▇▆▅▃ 02:18    │
│   2  ● idle     nightly_docs interval·1h     73 ✗0    ▁▁▂▁▂▃▂▁ 41m      │
│   3  ● idle     standup_prep daily·09:00     18 ✗0    ▁▁▁▁▁▁▁▁ 16h      │
│   4  ● idle     poll_inbox   hourly·:15      210 ✗3   ▂▁▂▃▂▁▂▄ 9m       │
│   5  ● idle     rebuild_docs watch·docs/     55 ✗3    ▃▂▁▂▇▃▂▁ —        │
├────────────────────────────────────────────────────────────────────────┤
│ quitting…  draining deploy_stage          [Q] force-quit · kill all no │
└────────────────────────────────────────────────────────────────────────┘
```

## Consequences

- The supervisor gains a control receiver and a retained-spec table; its `run` loop
  becomes a select rather than a single block. With no channel attached the behavior is
  identical to today, so the existing supervisor suite stands.
- `service_paused` stops being dead code; the badge path that ADR-0024 wired but never
  exercised is now exercised.
- Start re-runs `init`: a service whose `init` is non-idempotent must tolerate a second
  run, or be written idempotent. Recorded here so it is a known contract, not a surprise.
- Quit is unchanged in mechanism — `q`/`Q` still drive the one `Shutdown` machine — so a
  forced quit still guarantees `kill_all`.

## Amendment — the manual force-abandon (force-stop a wedged service)

A cooperative `Stop` is **unbounded**: it waits for the service thread to join, however
long the fire takes (the STOP_JOIN_GRACE deadline was removed — the supervisor cannot tell
a wedge from a long fire, so it must not guess). A service whose trigger poll is parked in
an unbounded socket read therefore pins `Stopping` forever, and the only recovery was
`kill` on the daemon.

The operator escape hatch is a **manual force-abandon**, offered *only* while a service is
`Stopping`: `x` stops (today's graceful control), and `x` **again while it is `Stopping`**
raises a `y`/`n` confirm modal whose `y` sends a new `ServiceControl::Force`.

Force **kills the running work, then abandons the thread**. First it SIGKILLs the wedged
fire's in-flight run **child process group** — resolved via the per-fire run token the run
path registers in a small `ActiveRuns` registry (service → live token(s)) and cut through
the *same* `ChildProcessGroups` chokepoint `kill_all` reaps, going straight to SIGKILL with
**no** escalation grace (the operator already confirmed the destructive modal; the
escalation ladder's SIGINT + multi-second grace is exactly the window a killed agent uses to
finish its side effect — a mail-send, a commit). So the live agent and everything it spawned
die *now*, and a force-stopped service can no longer act on the world after the operator
stopped it — the bug this amendment fixes (without the kill, a service force-stopped mid-fire
could still send an email, because the `claude` agent ran to completion).

What Force still cannot do is kill the **thread** — **Rust cannot kill a thread**. So after
the child group is cut it stops *waiting* on the join, marks the service, and **leaks** the
thread (with whatever socket/fd it holds). The service lands in a **poisoned** state,
rendered as `Crashed` carrying a reason that says the thread was abandoned. A poisoned
service is **not** re-armable (`[s]`/`[r]` are suppressed and the daemon refuses a `Start`):
a zombie poller may still hold the trigger's board claim, so arming a second thread on the
same service is a correctness hazard. If the wedged fire's child already exited (the thread
is stuck but no child is live), the token resolves to no group and the kill is a no-op — the
abandon proceeds exactly as before.

**The poison is the *thread's* liveness, and lasts exactly as long.** The hazard above is a
statement about a thread that is *still running*, and the supervisor is told precisely when
that stops being true: the joiner spawned at `Stop`/`Restart` dispatch survives the abandon
(neither `Stopping` nor `Abandoned` holds the handle), so when the leaked thread finally
exits it posts the terminal `Event::Stopped`. `finish_stop` **reclaims** the entry on that
edge — `Abandoned → Stopped`, emitting the ordinary `service_paused(true)` — so the service
parks and `[s]`/`[r]` re-arm it with **no daemon restart**. The reclaim is uncounted (it
returns `false`): a graceful drain never counted the abandoned service, so decrementing there
would end a real drain one settle early. While the thread genuinely has *not* joined the
`Start` guard still refuses it, unchanged. The reclaim parks `Stopped` rather than
auto-re-arming: a Force taken from `Restarting` already resolved its waiters `Undelivered`
and dropped the restart intent, so reviving it minutes later would arm a service the operator
last told to stop.

Because a poisoned service and a **plain** init-fault crash both render `✕ Crashed` yet
only the poisoned one is unstartable, the TUI *surfaces* the distinction rather than
leaving the operator to wonder why `[s]` vanished: the info view carries a `Recovery` row
(`force-abandoned; its thread has not finished yet`) and the selected-service footer shows
an inert `✕` note with the same wording (both keyed off `card.poisoned`, echoing the
force-abandon modal), with **both** re-arm keys gated off — `[s]` and `[r]` alike, at the
hint (dimmed since the [2026-08-12 amendment](#amendment-2026-08-12--key-gating-renders-it-does-not-compose))
*and* at the dispatch, per service and folded over a group's members. A plain crash carries
neither — it stays re-armable, so the live keys and the absent note are themselves the signal
that a fresh `s` will re-run `init`.

The **daemon-side** surfaces carry the same contract, so the poison is legible without an
attached client: `daemon.log` records a distinct `service <name>: abandoned (<reason>)` verb
(a re-armable crash logs `crashed`) and the reclaim's `service <name>: stopped`; `afkd status`
moves the service off its last live value onto the coarse `crashed` state and back to
`stopped` on the reclaim; and a `reload` that stages a new recipe onto a poisoned service says
so — *staged, but the service is force-abandoned — it adopts the new config once its thread
finishes* — instead of the `restart to adopt` advice it cannot take. A poisoned service stays
in the reload's running set throughout: its leaked thread really is alive, so a config-removed
one is honestly `orphaned`, not `dropped`.

Force is an **operator decision, not an automatic guess** — the confirm modal states the
blast radius (how many stuck services `y` hits) *and*, before `y`, both halves of what force
does: it **kills the running work** (the agent + its children, so no orphaned side effect)
but **abandons the wedged thread**, which the service only reclaims once that thread finishes
on its own — so the key neither over- nor under-sells what it does. It is a **pre-drain**
action: force-stop the wedged service first, then `afkd_quit`/SIGINT drains cleanly because
nothing is left in `Stopping`.
The real cure for the wedge class is **bounding the trigger I/O**, not this key — force is
the escape hatch, not the fix. `Command::Force` is additive (an older peer decodes an
unknown tag to `Unknown`), so `PROTO_VERSION` does not move.

## Amendment (2026-08-12) — key gating renders, it does not compose

*§Key gating above is **reversed**.* An operator key whose gate is closed for the selected
row is no longer *omitted*; it is **printed dim**. The gate moved from composition to
rendering: `Keys::hint_gated` always builds the cell and sets `Hint::Key { live }`, the
`legend` width/shape math is blind to the flag, and `shell::hint_line` is the one place it
is read (`DarkGray` + `DIM` on the key **and** its label under colour, "not bold" under
`NO_COLOR` — no new hue, `docs/tui-style.md` §5).

**Why.** With the gate at build time the footer's *shape* was a function of the badge. Every
time the daemon moved a card the block of keys under the operator's eyes reflowed — the same
service one keystroke apart painted a 58-column grid and then a 45-column one, and a
`Starting` card dropped its whole actions column, sliding the remaining three 13 columns
left. Those keys are what the operator reads while waiting for a service to settle, which is
exactly when they move most. The cells and their order are now a constant of the **arm**
(service row / group header); only their weight tracks the state, and the whole service
ladder collapses onto one set of band edges.

**One `x` cell, one gesture.** The `stop` / `force-stop` pair is folded into a single cell
whose *label* flips: a `Stop` whose selection holds ≥1 `Stopping` target opens the
force-confirm modal *instead of* writing a stop, so `x` there means force-stop and nothing
else. This also fixes an over-advertisement — a mixed group used to offer `x stop` **and**
`x force-stop`, though pressing `x` could only ever force.

**Unchanged.** An **unbound** action still renders no hint at all (there is no glyph to
print — a different thing from a glyph that is not pressable *now*). The drain still
**removes** its refused cells rather than dimming them (`Keys::quitting` makes a
`REFUSED_WHILE_QUITTING` action read as unbound). Dispatch still gates independently, so
pressing a dim key is a silent no-op: no wire command, no flash. The poisoned card's `✕`
recovery note stays conditional — it is a `Note` explaining the dim `s`/`r`, not a key.

**The cost, and what pays it.** Four fixed cells are wider than 0–3 gated ones, so the
3-row rung moves 58 → 69 columns. Below it the footer **sheds the dim cells** and re-grids
before it hides the hotkeys (`legend::shed_dim`), and because the shed cell set *is* the old
build-time gate's, 58–68 columns render exactly what they always did. One residual jump
remains and is accepted: `x force-stop` is 12 columns against `x stop`'s 6, so a card wedged
in `Stopping` widens its actions column by 3 — one state, entered by the operator's own `x`,
against the old reflow on every state change.

## Amendment (2026-11-07) — the list footer is five keys

The list footer is no longer the grid of every key. It is five fixed keys — `t run now`,
`o output`, `Enter peek`, `x stop` and `? help` — on every selection, each printed dim rather
than dropped when the selection cannot take it now, so the gating rule of the 2026-08-12
amendment still holds for them, and `x` keeps its one `stop` / `force-stop` cell. The keys
that left the footer (`s`, `r`, the lane pairs, the views, the moves and the globals) are in
the `?` overlay, and dispatch still gates them; the poison `✕` note left with `s` and `r`,
and the info view's `Recovery` row still says what lifts it. The dim-cell shed rung
(`legend::shed_dim`) that amendment's "The cost" describes is gone with the list grid, since
no categorised footer carries a dim key now. A terminal too narrow for the five drops keys
from the right instead, `? help` last (`docs/tui-style.md` §7).

## Relates / builds on

- **[ADR-0024](0024-interactive-tui-dashboard.md)** — supplies the `Reporter`/
  `service_paused` it drives and the `run -i` thread split; this fills ADR-0024's
  explicitly-deferred "control seam".
- **[ADR-0025](0025-tui-list-view.md)** — renders the `stop`/`exiting` badges and gates
  the `s`/`S` keys this seam backs.
- **[ADR-0012](0012-service-lifecycle-hooks.md)** — `init`/`cleanup` are the hooks a
  start/stop replays.
