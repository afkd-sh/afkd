# ADR-0043 — Service `autostart` property

Status: accepted, 2026-07-01. A service-level `autostart` boolean (default `true`)
that decides, **at process boot only**, whether a service comes up armed and running
(today's behaviour) or is seeded in the parked `Stopped` state with its trigger
un-armed. This is a **shipped** record: it documents the code, its
initial-state-only semantics, and its relationship to the lifecycle, start/stop, and
cold-reload ADRs.

Scope: one new boolean key on the `service` block in `afkd-config`, threaded onto the
`SupervisedService` recipe, and one boot-time branch in `afkd-engine`'s `arm_all`. It
reuses the existing `Stopped` state ([ADR-0026](0026-service-control-seam.md)), the
shared `parse_bool` vocabulary
([ADR-0033](0033-command-steps-as-fallible-operations.md)), and the existing
`service_paused` event ([ADR-0024](0024-interactive-tui-dashboard.md)). No new runtime
state, control verb, badge, or reload path.

> **Amended 2026-11-20 — a reload reads `autostart` for the services it adds.** A
> reload-added service now starts or stays stopped as its `autostart` says, as boot does,
> through an `Insert` followed by a `Start` sent after the reload's verdict is broadcast. A
> flip on a service already there still starts or stops nothing: it is `changed` but never
> `stale`. This reverts "`autostart` is not consulted on reload" below; the reasoning,
> including the accepted tradeoff that a rename starts the new name beside the old name's
> orphan, is in the 2026-11-20 amendment of
> [ADR-0028](0028-cold-reload.md).

---

## Context

Every service in a config is armed and running the instant `afkd` boots: `arm_all`
arms *every* service on its own thread. The only way to keep a fully-defined service
inert from boot was to delete or comment out its block — losing the trigger, `init`,
and lifecycle definitions in the process.

Operators want a service to **exist but not run on its own from boot**: it stays
fully defined (trigger, `init`, `on_trigger`, `cleanup`) but comes up parked, and only
begins polling/firing once it is manually started. The machinery for a parked service
already exists — the `Stopped` state and the `s`/`Start` control
([ADR-0026](0026-service-control-seam.md)), the state a reload-added service is seeded
into ([ADR-0028](0028-cold-reload.md)). The one thing missing is a way to *ask* for
that parked state from config at boot.

## Decision

A service-level boolean property, `autostart`, defaulting to `true`:

```
service worker {
  autostart false
  trigger interval { every 30s }
  on_trigger { run_agent coder }
}
```

- **Default / absent key ⇒ `true`.** A service with no `autostart` key is
  byte-for-byte today's always-armed service. The flag is a plain `bool` with a `true`
  default at every hop (config → model → recipe), so every existing config is
  unchanged — no `Option`, no tri-state.
- **Value vocabulary.** The value is a bare word parsed by the shared `parse_bool`
  (`yes/true/1/on` ⇒ true, `no/false/0/off` ⇒ false). A malformed value (`autostart
  maybe`), a quoted value (`autostart "true"`, which lexes as a `Str` so `read_word`
  yields `None`), or a missing value (a bare `autostart`) is a **hard load error**
  (`ConfigError::InvalidServiceProp`), not a silent default — matching the strictness
  of the step-level bool props (`detached`/`force`).

## Initial-state-only semantics

`autostart` governs a service's **initial state only**: it is read in `arm_all` at boot,
and for a service a reload adds (the amendment above), never by a service already there:

- `autostart true` ⇒ arm the service Running, exactly as today: `init` runs, the
  trigger arms and fires, `cleanup` runs at stop.
- `autostart false` ⇒ seed the service in the parked `Stopped` state with its trigger
  **un-armed** — structurally identical to a reload-added service. Because the trigger
  never arms, `init` does **not** run at boot.

A manual start (interactive `s`) of a boot-`autostart false` service goes through the
existing [ADR-0026](0026-service-control-seam.md) `Start` path: it arms the trigger on
a fresh thread and — being symmetric with first boot — **runs `init`** at that point.
`Start` always arms regardless of `autostart`, so the flag is deliberately **not**
carried onto the retained spec: storing it there would be dead state that could
mislead a reader into thinking `Start` consults it.

The boot seed announces the parked state with `service_paused(true)`, so an
interactive front-end settles the card `Starting → Stopped` through the existing fold
and enables `s` (no TUI change). Under the headless `NoopReporter` this is a no-op.

## Relationships

- **[ADR-0012](0012-service-lifecycle-hooks.md) (init/cleanup lifecycle).** `init`
  runs when the trigger arms. A boot-`autostart false` service simply **defers** `init`
  to its manual start — it is not skipped, just not run at boot. `cleanup` still runs
  on every exit path as before.
- **[ADR-0026](0026-service-control-seam.md) (start/stop seam).** `autostart false`
  reuses the existing `Stopped` state and the `s`/`can_start` gating — no new state,
  badge, or control verb. A parked-at-boot service is the same shape a runtime
  `Stop`/`Insert` produces, so `Start`, `Stop`, drain, and force-quit already handle
  it.
- **[ADR-0028](0028-cold-reload.md) (cold reload).** A reload reads `autostart` for the
  services it **adds**: each is inserted parked, seeded as its `autostart` says, and
  started after the verdict when it is true, as boot starts it (ADR-0028's 2026-11-20
  amendment). A **running** service is never stopped or started by a reloaded `autostart`.
  Editing `autostart` on a running service counts it as `changed` in the reload summary
  but never marks its card `stale` and never restarts it (see ADR-0028's `changed` vs
  `stale` amendment).

## Consequences

- The DSL can hold a fully-defined service inert from boot with one key; a service
  with no `autostart` key stays the always-armed default (opt-in).
- **Headless dead-end (accepted).** Headless `run` has no start control, so an
  `autostart false` service headless is inert for the run's lifetime and never fires.
  Boot does not hang, error, or block other services because one entry is parked
  Stopped (the seed is un-armed, so nothing waits on it); the other services run
  normally. A headless start control is future work.
- **`autostart` is `changed`, not `stale`.** The reload reconcile compares the whole
  `Service` (its `EffectiveDef`), so flipping `autostart` counts the service as `changed`
  — but `stale` is compared autostart-blind, because a running instance never reads the
  field and a restart would deliver nothing. See ADR-0028's `changed` vs `stale`
  amendment. Either way a flip on an existing service starts, stops and restarts nothing.
- The wiring is a thin composition: the `autostart` field on the config `Service`, the
  grammar `RawService`, and the engine `SupervisedService`; one parse arm; one
  `InvalidServiceProp` error variant; and the arm-vs-seed branch in `arm_all`. No new
  `Step`, `ServiceState`, control verb, badge, or reload path. Covered red-first, one
  behaviour at a time, across the config, engine, TUI, and reload layers.
