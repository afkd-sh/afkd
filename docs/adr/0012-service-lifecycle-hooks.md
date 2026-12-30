# ADR-0012 — Service lifecycle hooks (`init`/`cleanup`) and the per-fire body rename (`steps`→`on_trigger`)

Status: accepted; **implemented**. Two new optional `service` blocks — `init` (run
once when the service starts, before its trigger arms) and `cleanup` (run once when
the service stops, on the way out) — plus the rename of the per-fire body `steps` to
`on_trigger`, which the new pair makes necessary.

Scope: a config-DSL addition (ADR-0007 service grammar) and a supervisor-level
lifecycle wrap (ADR-0005 one-thread-per-service drive loop). It **consumes** the
ADR-0007 step-body grammar (reused verbatim), the ADR-0008 §8 service sandbox (which
covers the new spawns unchanged), and the ADR-0009 §8 `StopToken`-in-interpreter
plumbing (which `cleanup`-during-shutdown needs). It adds **no `Step` kind, no
provider, and no vendor name**, and touches no trigger provider.

---

## 1. Context — the problem

A `service` today is a working directory + a `trigger` + a single body, `steps`, run
**on every trigger fire** (ADR-0005, ADR-0007). There is no place to put work that
should happen **once per service lifetime**:

- **Setup before any fire.** Create a cache/scratch dir, fetch a base revision, load
  secrets, warm a tool — work the per-fire body assumes is already in place. Today it
  must be smeared into every fire behind an idempotence guard
  (`if "test -d .cache" { … }`), which runs the check on every fire and still races
  the first one.
- **Teardown after the last fire.** Release a lock, remove a scratch tree, deregister
  — work that must run when the service is shutting down, exactly once, including on
  graceful drain. Today there is nowhere for it: the drive loop just ends.

Both are lifecycle moments the per-fire body cannot express, because the per-fire body
is by definition *per fire*. So the service body grows from one block into three: a
once-at-start block, the per-fire block, and a once-at-stop block.

Once the body is a lifecycle trio, the name `steps` is wrong for the per-fire block: it
reads as a generic bucket where its siblings name *when* they run. It is renamed
`on_trigger` — the block that runs **each time the trigger fires** — so the three read
`init` / `on_trigger` / `cleanup` (§3).

Non-goals (deferred — §9): a per-service `init` timeout; a configurable init-failure
policy; any lifecycle hook on an *agent* or a *workflow* (this is service-only).

---

## 2. Decision — `init` and `cleanup` are once-per-service-lifetime step bodies

Two new optional keys in the `service` block, each a step body with the **exact**
grammar of `on_trigger` (was `steps`):

> **Note (later rename).** The per-fire body renamed here (`steps`→`on_trigger`)
> was itself later renamed again to `run`, and the working-directory key `root` to
> `work_dir`. The transitional `on_trigger`/`root` aliases were **removed** (no
> back-compat before 1.0, [ADR-0069](0069-no-backward-compat-before-1.0.md)): the
> keys are `run` and `work_dir`, full stop. The example below uses those spellings.

```
service nightly_docs {
  work_dir "/home/user/Projects/acme"
  sandbox repo-only

  init {                                 # once, at service start, before the trigger arms
    run_cmd "mkdir -p .afkd/cache"
    if "test -f .env" { run_cmd "./scripts/load-secrets.sh" }
  }

  trigger interval { every 1h }

  run { run_workflow ship_task }         # every fire (formerly `steps`)

  cleanup {                              # once, at service stop — always runs
    delete_file ".afkd/cache/.lock"
    run_cmd "rm -rf .afkd/cache/tmp"
  }
}
```

`Service` gains two `Vec<Step>` fields, `init` and `cleanup`, both defaulting to empty
(a service with neither is exactly today's service). They reuse the `Step` enum and the
step-body parser verbatim — so `run_cmd`/`run_agent`/`run_workflow`/`if`/`worktree`/
`repeat`/`in_parallel`/`sleep`/`file_exists`/`delete_file` all work inside them with
**no new grammar**. `SERVICE_KEYS` gains `init` and `cleanup` (and renames
`steps`→`on_trigger`, §3).

The lifecycle order is fixed and total:

```
init  →  trigger.drive(  on_trigger, on_trigger, … )  →  cleanup
once              per fire, until stop                    once
```

`init` runs to completion **before** the trigger is armed (before any fire is
possible); `cleanup` runs **after** the drive loop returns (after in-flight fires
drain, §6).

---

## 3. Decision — rename `steps`→`on_trigger`, a clean total hard break

`steps` is **service-exclusive**: it appears only in `SERVICE_KEYS` and its single
parse arm (`crates/config/src/grammar.rs`); workflow bodies are written bare, not
wrapped in a `steps { }`. So the rename is total — there is no other `steps` to keep in
sync, and no collision.

It is a **hard break**, not an alias: `steps` is removed from the grammar, and a config
that still uses it fails to load with "unknown service key `steps` — did you mean
`on_trigger`?" (the existing did-you-mean path that already covers unknown service
keys). No deprecation window. afkd is pre-1.0, configs are hand-authored and few, and
carrying two names for one block to save a one-word edit is exactly the grammar debt
this project avoids. The diagnostic makes the migration a mechanical, self-explaining
rename.

The name is **`on_trigger`**, not `main`/`run`/`each`:

- **`main` was rejected** — it reads as a single entrypoint (`fn main`, run once), but
  this is the one block that *repeats*, once per fire. A name that implies "once" for
  the only per-fire block is actively misleading.
- The three blocks are deliberately **not one uniform family**: `init`/`cleanup` are
  once-per-lifetime lifecycle verbs, and the middle is a per-fire **event hook**.
  `on_trigger` advertises that repetition and pairs with the `trigger` block right
  above it ("on trigger, do this").
- **A uniform `on_start` / `on_trigger` / `on_stop` set was rejected**: a service-level
  `on_start` would collide with the trigger's *nested* `on_start` card-lifecycle hook
  (ADR-0006 trigger settings; `on_start`/`on_finish`/`on_fail`), putting two different
  `on_start` blocks at two scopes in one service. `init`/`cleanup` are collision-free
  and unambiguously mean "once."

> **Note (2026-07-04, amended 2026-07-09):** the trigger's nested card-lifecycle hooks
> have since been renamed `on_start`→`on_claim` (through an intermediate `pick` verb —
> see the 2026-07-09 note) and `on_finish`→`on_done` (`on_fail` unchanged). The
> specific collision this bullet guarded against no longer exists — a service-level
> `on_start` would no longer clash with a trigger key of the same name. The rejected
> alternative above is preserved verbatim as the reasoning at decision time; the
> decision itself stands, since `init`/`cleanup` remain the clearer once-per-lifetime
> verbs regardless.

> **Note (2026-07-09):** the claim hook was hard-renamed a second time, from the `pick`
> verb to `on_claim`, across all four trigger vendors (Trello, Gitea, GitHub, GitLab).
> No alias, no deprecation window: an unmigrated config now fails with the vendor's
> ordinary unknown-key error. The reason is vocabulary, not behaviour — the hook fires
> the moment afkd *claims* a unit of work, and `claim` is the verb the surrounding code
> and data already speak (`claim_wins`, the `afkd/claimed` label, the race-detecting
> claim path, the `add_member`/`require_member` intake gate). The `pick` verb was a
> synonym with no other home in that vocabulary, and it read confusingly beside
> Trello's unrelated `pick_from` *source-list* key, which is untouched.

---

## 4. Decision — the supervisor runs `init`/`cleanup`; triggers stay ignorant

This is the load-bearing separation-of-concerns decision.

A service's once-per-lifetime work brackets the trigger's drive loop — but it is **not
the trigger's concern**. The supervisor spawns one thread per service and hands it to
`trigger.drive(&runner, &clock, &stop)` (`crates/engine/src/supervisor.rs`); that
boundary is exactly where "once before / once after" lives. So:

- The **supervisor-side service wrapper** runs `init` once (via the existing
  `StepsRunner`, the same interpreter that runs `on_trigger`), then — only if `init`
  succeeded (§5) — calls `trigger.drive(...)`, then runs `cleanup` once on the way out.
- **No trigger provider learns anything.** The `Trigger`/drive seam is unchanged; no
  trigger gains an `on_init`/`on_stop` method. `init`/`cleanup` are step bodies the
  *engine* runs around the trigger, not settings the trigger interprets.

This keeps the feature out of every vendor trigger (Trello, interval, …) and reuses the
interpreter wholesale: `init`/`cleanup` are just two more `run_once`-shaped invocations,
run on the service thread, before and after the drive loop. The trigger remains "a thing
that decides *when* to fire `on_trigger`," nothing more.

---

## 5. Decision — failure semantics: `init` fault downs one service; `cleanup` always runs

- **`init` fault → that service only.** If `init` faults, the wrapper **skips the drive
  loop entirely** (no fire ever runs), runs `cleanup`, logs the fault, and lets the
  service thread exit. **Other services keep running** — this is the thread-per-service
  isolation of ADR-0005, not a process-fatal abort. A bad `init` in one service is that
  service's failure, consistent with how a faulted run in one service does not take the
  process down.
- **`cleanup` always runs.** It runs on every exit path from the service: a clean
  shutdown, a faulted drive loop, **and a faulted/partial `init`**. Because it must
  tolerate a half-initialized state, `cleanup` bodies are written defensively: a
  `delete_file` that may race an absent target uses `{ force true }` to no-op on
  absence (ADR-0033 §6, which made bare `delete_file` strict); `run_cmd "rm -rf"`
  uses `-f`. This is documented on the `cleanup` field so the contract is visible
  at the model.
- **`cleanup` faults are best-effort.** A fault inside `cleanup` is logged and does not
  change the service's exit; there is nothing after `cleanup` to abort. (If `init` and
  `cleanup` both fault, both are logged; the service is down regardless.)

The one asymmetry to keep straight: `init` failure *gates* the drive loop (no fires),
`cleanup` failure gates *nothing* (it is the last thing that runs).

---

## 6. Decision — `cleanup` runs on graceful drain, stop-aware and bounded

`cleanup` is most valuable precisely when the service is being **shut down**, so it must
run on the graceful-drain path, not only on a self-terminating drive loop. The
supervisor's first interrupt broadcasts `stop()` and drains by *joining* the service
threads (ADR-0005 / ADR-0009 §7). `trigger.drive(...)` observes the stop and returns;
the wrapper then runs `cleanup` on that same thread before the join completes.

Two consequences follow:

- **`cleanup` runs under the run `StopToken`** (ADR-0009 §8 routed it into the
  interpreter). Its steps are stop-aware: a `sleep` or interruptible wait inside
  `cleanup` wakes immediately, and a `cleanup` cannot park a thread indefinitely against
  shutdown.
- **`cleanup` cannot block shutdown forever.** It is best-effort within the drain
  window; the existing escalation is unchanged — a second interrupt hard-kills every
  spawn via `ProcessGroups::kill_all`, including anything `cleanup` started. `cleanup` is
  a courtesy on the way down, not a barrier.

So `cleanup` gets to run on shutdown, but never at the cost of a hung drain.

---

## 7. Decision — `init`/`cleanup` spawns run under the service sandbox

Both blocks run under the service's `sandbox` policy (ADR-0008 §8), identical to
`on_trigger`. A service's confinement is a property of *the service*, not of one of its
three bodies — `init` fetching a base revision and `cleanup` removing a scratch tree are
exactly the spawns a `network none` / `read_write "."` policy is meant to bound. There
is no per-block sandbox override; the service-level policy is the whole service's
confinement, full stop.

---

## 8. Crate placement

| Concern | Home |
|---|---|
| `init`/`cleanup` parse, `steps`→`on_trigger` rename, did-you-mean on `steps`, two `Vec<Step>` model fields | `afkd-config` |
| supervisor-side wrapper: run `init` → `drive` → `cleanup`; `init`-fault gating; `cleanup`-always + best-effort; `cleanup` under `StopToken` on drain | `afkd-engine` |

No provider crate is touched; the feature names no vendor. `config` gains two keys, one
rename, and reuses the existing did-you-mean diagnostic; `engine` gains the bracket
around `trigger.drive(...)` and the failure/drain handling above. No new `Step` variant,
no new seam.

---

## 9. Phasing

- **Slice A — DSL.** `Service.steps`→`Service.on_trigger`; add `init`/`cleanup` fields
  and `SERVICE_KEYS` entries; `steps`→did-you-mean. Update `examples/afkd.conf` and
  fixtures. Ends green + SoC critique.
- **Slice B — lifecycle wrap.** Supervisor runs `init` before `drive` and `cleanup`
  after; `init`-fault skips `drive` and downs only that service; `cleanup` always runs.
- **Slice C — drain.** `cleanup` on graceful shutdown under the run `StopToken`,
  best-effort within the drain window; tests for stop-mid-`cleanup` (via `FakeClock`).
- **Deferred (§1 non-goals)** — per-service `init` timeout; a configurable init-failure
  policy (`on_init_fail down|abort`); lifecycle hooks on agents/workflows. Revisit only
  if real configs need them.

---

## 10. Open questions

- **`init` ordering vs. trigger construction.** The trigger object already exists when
  `drive` is called; `init` runs before `drive`, i.e. before the trigger *arms*, not
  before it is *built*. Confirm no trigger does observable work (network, registration)
  at construction that should sit behind `init`.
- **`cleanup` vs. in-flight drain.** For the Trello trigger, `drive` returns after the
  current card finishes (a service works one card at a time; per-service concurrency was
  since removed); `cleanup` runs after that. Confirm "after the last in-flight fire
  completes" is the intended point, not "as soon as stop is signalled."
- **Single-service configs and `init` fault.** §5 keeps an `init` fault non-fatal (one
  service down). In a one-service config that means the process stays up doing nothing.
  Confirm that is acceptable (vs. exiting non-zero when *all* services are down) —
  likely a later supervisor-level "all services down → exit" concern, not this ADR's.

---

## 11. Consequences

- **The service body is a lifecycle trio.** `init` / `on_trigger` / `cleanup` —
  once-at-start, per-fire, once-at-stop — names *when* each block runs and retires the
  misleading generic `steps`.
- **Zero new vocabulary below the service.** Both blocks reuse the `Step` grammar and
  the `StepsRunner` verbatim; no new step kind, no new seam, no trigger change.
- **Triggers stay ignorant.** Lifecycle is the engine's bracket around `drive`, so no
  vendor trigger grows a lifecycle method — the SoC win.
- **Failure stays isolated.** A bad `init` downs one service and still runs its
  `cleanup`; other services are unaffected.
- **Shutdown stays responsive.** `cleanup` runs on graceful drain under the existing
  `StopToken`, and the second-interrupt hard-kill still backstops a slow `cleanup`.
- **Cost — one hard break.** Existing configs must rename `steps`→`on_trigger`; the
  did-you-mean diagnostic makes it a mechanical one-word edit.
