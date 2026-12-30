# ADR-0052 — Per-service lifecycle steps + rename `afkd_restart` → `afkd_quit_and_restart`

Status: accepted. Additive DSL surface plus one rename. Four per-service lifecycle
verbs — `afkd_start` / `afkd_stop` / `afkd_restart` / `afkd_trigger`, each taking a
`self | <name>` operand and an optional `{ wait; timeout }` block — that reach the
supervisor's existing per-service control seam from config, and a rename of today's
bare daemon-wide `afkd_restart` step to `afkd_quit_and_restart` so the two no longer
collide. The one genuinely new machinery is a **write-side control handle threaded
into `RunContext`** (the mirror of the read-only [`ReportHandle`](../../crates/engine/src/context.rs))
and a supervisor-side `ServiceControl::Restart { name }` variant; everything else
reuses the control channel, the by-name registry, and the `FireGate` already in the
tree.

**Extends [ADR-0026](0026-service-control-seam.md)** (the `ServiceControl` channel and
the quit/drain machine), **[ADR-0028](0028-cold-reload.md)** (the by-name registry and
the "reload never auto-starts a `Stopped` service" rule), **[ADR-0043](0043-service-autostart-property.md)**
(the parked `Stopped` seed state), and **[ADR-0049](0049-afkd-self-update.md)** (whose
nullary `afkd_restart` this ADR renames). It reuses [ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)'s
bounded-deadline drive for the `timeout` wait and [ADR-0007](0007-config-dsl-revision.md)'s
value production for the operand.

This record settles the design so the implementation has nothing left to invent.
It names the touch points but implements none of them — **no code, config, or test is
changed by this ADR.**

> **Amendment (2026-07-09) — the `wait: true` completion seam.** Most of this ADR has
> since landed: the rename (§2), the grammar and `Step::AfkdLifecycle` (§3), the
> write-side [`ControlHandle`](../../crates/engine/src/control.rs) on `RunContext` and
> `ServiceControl::Restart { name }` (§5), and the validate-time rejections (§8). One
> part did not, because it was under-specified. §4 promises that a `Named` action with
> `wait true` (the default) "blocks the step until the supervisor confirms the action
> completed" — but it names **no back-channel able to carry that confirmation**. A
> running step holds only the send-only `ControlHandle` (`control.rs:180`) and the
> call-in `ReportHandle` (`context.rs:103`); [ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)'s
> deadline can *bound* a wait but cannot *signal* it early. So `wait true` — and any
> `timeout` — is today a hard validate error (`ConfigError::LifecycleWaitUnsupported`,
> `validate.rs:590`/`:598`), and `interp.rs:810` dispatches fire-and-forget only.
>
> This amendment specifies that seam in a new **§5a**, and corrects **§4**, **§5**,
> **§6**, **§8**, and **§10** where they are wrong about it. It is still design-only:
> no code, config, or test is changed here either.

---

## 1. Context

afkd already has everything a per-service lifecycle step needs on the runtime side, but
**no config surface reaches it**:

- A **per-service control channel.** `ServiceControl`
  ([`crates/engine/src/control.rs:56`](../../crates/engine/src/control.rs)) carries
  `Start { name, recipe }` / `Stop(name)` / `Fire { name }` / `Insert(svc)` /
  `AbortShutdown`. A front-end holds the `ControlSender` half
  (`control.rs:105`/`:120`), the supervisor owns the receiver via
  `Supervisor::with_control(Some(rx))` (`supervisor.rs:363`), and `dispatch_control`
  (`supervisor.rs:795`) maps each variant onto the running-service registry.
- A **by-name registry.** The supervisor's select loop drains controls against a
  `HashMap<String, Service>`, so `Stop("nightly")` / `Fire { name: "nightly" }` already
  address one service by name.
- A **single-slot fire coalescer.** The `FireGate`/`FireSlot`
  ([`crates/engine/src/fire.rs`](../../crates/engine/src/fire.rs)) is the max-1-pending
  seam an operator `[t]` fires through.

The only reachers of this channel today are the **interactive dashboard** — `t` fires
(`interactive.rs:1089` `fire_selected` → `ServiceControl::Fire`) and `r` restarts
(`shell.rs:87` `Control::RestartSelected` → `restart_selected` at `interactive.rs:866`).
A headless `run` attaches **no** control channel, and the DSL has no verb that speaks to
it at all.

Meanwhile the current bare daemon-restart verb — `afkd_restart`
([ADR-0049](0049-afkd-self-update.md) §3), a nullary keyword that drains every service
and re-execs the install path — occupies exactly the name a natural **per-service**
restart wants. This ADR does two things: it (a) adds the four lifecycle verbs as a
config surface over the existing seam, and (b) renames the daemon verb out of the way.

---

## 2. The rename: `afkd_quit_and_restart`

The existing bare, nullary daemon step is renamed keyword `afkd_restart` →
`afkd_quit_and_restart`, and its model variant `Step::AfkdRestart`
([`crates/config/src/model.rs:160`](../../crates/config/src/model.rs)) →
`Step::AfkdQuitAndRestart`. **Behaviour is unchanged**: drain every service on `q`'s
`StopToken` path, force-kill a wedged service after the `[5s, 1s, 1s]` escalation grace,
then re-exec the freshly-installed binary on the same PID + TTY
([ADR-0049](0049-afkd-self-update.md) §4/§6). Only the spelling and the variant name
change.

`afkd_quit_and_restart` is chosen over the alternatives weighed:
`afkd_daemon_restart` stutters ("daemon restart" reads as one word twice), and
`afkd_reexec` is opaque — it names the mechanism (`execve`), not the operator-visible
effect ("quit, then come back up on the new binary"). `afkd_quit_and_restart` reads as
what it does.

**Separation — the reader must not confuse the two restarts.** After this ADR there are
two restart verbs, and they are deliberately different:

| | `afkd_quit_and_restart` | `afkd_restart <self\|name>` |
|---|---|---|
| Scope | the **whole daemon** (the afkd process) | **one named service** |
| Operand | none (nullary) | required (`self` or a service name) |
| Effect | drain all → `execve` the install path, same PID/TTY | stop that one service, then re-arm it (§5) |
| Trigger arming | irrelevant (the process re-execs) | **re-armed** for the one service |

The mnemonic: `afkd_quit_and_restart` restarts *afkd*; `afkd_restart <name>` restarts *a
service*. The nullary form has no operand precisely so a reader can't accidentally write
`afkd_quit_and_restart nightly` and mean a service.

**Back-compat: bare `afkd_restart` is a hard load error, not a silent alias.** After the
rename, keyword `afkd_restart` *is* the per-service verb and *requires* a `self | <name>`
operand. An old daemon-wide `run { afkd_restart }` therefore fails at load as a
**missing-operand** fault, carrying a suggestion hint that points at
`afkd_quit_and_restart`. This mirrors [ADR-0038](0038-remove-bare-string-if-guard.md)'s
"hard break + migration hint" precedent. A silent alias is rejected: it would leave two
spellings for the whole-daemon restart and re-introduce exactly the confusion the rename
removes. A loud fault forces the one-line migration (§9) and is caught statically, at
load, not at some later runtime.

---

## 3. Grammar / DSL

The four verbs share one grammar shape: `keyword <operand> { wait <bool>; timeout <dur> }?`.

### Keyword set

Add `afkd_start`, `afkd_stop`, `afkd_restart`, `afkd_trigger`, and
`afkd_quit_and_restart` to `STEP_KEYWORDS`
([`crates/config/src/grammar.rs:73`](../../crates/config/src/grammar.rs)), and drop the
bare-nullary parse of `afkd_restart` (`grammar.rs:1542`). The five new keywords are steps
like any other — valid in `run { … }` / `on_trigger` / `init` / `cleanup` bodies; scope
judgements ("only meaningful under a live supervisor") stay validate/runtime concerns,
not grammar ones, exactly as `break` and the old `afkd_restart` already are.

**Addendum (2026-07-15):** the self-control verb family gained a second **nullary**
verb, `afkd_reload` (beside `afkd_quit`), parsing to `Step::AfkdReload`. It is the
light, config-only counterpart to `afkd_quit`'s drain-and-bounce: it enqueues a reload
onto the existing coalescing channel and the daemon reconciles the config in place
between fires ([ADR-0028](0028-cold-reload.md)). Same grammar shape as `afkd_quit`
(no operand, no block); no new machinery beyond the reporter hop onto that channel.

### Operand

- `afkd_start` takes a **service Word only** (a `self` start is nonsense — the executing
  service is already running; §8).
- `afkd_stop` / `afkd_restart` / `afkd_trigger` take **`self` | a service Word**.

`self` is a **reserved word only in this operand position** — it lexes as an ordinary
`Word`, so there is **no lexer change** (exactly as [ADR-0051](0051-config-dsl-named-constants.md)'s
`@NAME` needed none). The parser records `target = SelfService` when the operand is
literally the word `self`, and `target = Named(w)` otherwise. The operand is read via the
same value-reader the other steps use — the bare-or-quoted `expect_value` path
`run_agent` reads its call-site name with (`grammar.rs:1500`), so `afkd_stop nightly` and
`afkd_stop "nightly"` are equivalent, and a missing operand (`{` or EOF where the operand
should be) faults just as `run_agent`'s absent name does.

### The optional `{ wait; timeout }` block

A **same-line** optional block, the identical shape as `run_cmd`'s prop bag
(`parse_run_cmd_props`, `grammar.rs:1798`) and `run_agent`'s override
(`parse_run_agent_override`, `grammar.rs:1714`): a `{` opening **on the same line** as
the operand opens the block; a newline ends a block-less step (so `afkd_stop nightly`
followed by another step on the next line never mistakes that step's block for its own).
The block carries a new key set — `["wait", "timeout"]` — parsed with the existing
`skip_unknown`/reject machinery (`grammar.rs:562`; `RUN_CMD_KEYS` at `grammar.rs:150` is
the template for a step-local key list).

**Reuse the existing typed readers — invent neither:**

- `wait <bool>` uses `parse_bool` ([`crates/config/src/settings.rs:396`](../../crates/config/src/settings.rs),
  the `yes/true/1/on` set).
- `timeout <dur>` uses `parse_duration` ([`crates/config/src/cursor.rs:216`](../../crates/config/src/cursor.rs)).

### Model

One new `Step` variant beside the others (`model.rs:65`):

```rust
Step::AfkdLifecycle {
    action: LifecycleAction,      // Start | Stop | Restart | Trigger
    target: LifecycleTarget,      // SelfService | Named(String)
    wait: Option<bool>,           // None ⇒ apply the target-dependent default (§4)
    timeout: Option<Duration>,    // None ⇒ unbounded (bounded only when set)
    line: usize,                  // source line, for diagnostics
}
```

One variant carrying an `action` enum, **not four near-duplicate variants**: the four
verbs share grammar, validation, and dispatch, and differ only in the emitted
`ServiceControl` (§5). A single variant minimizes the match arms every consumer must
carry — `interp.rs` dispatch, `step_label` (`interp.rs:144`), the property-test
serializer (`grammar.rs:5854`), the `consts.rs:614` / `app/src/lib.rs:2016` step-walkers.
`wait: None` (rather than resolving a default at parse time) keeps the default rule in
**one place** (§4), where it can see the target.

---

## 4. Wait semantics

- **Default:** `wait = true` for a `Named` target the step is not itself part of;
  `wait = false` for `SelfService`, for a `Named` target that *is* the executing
  service, and — under [ADR-0047 #8](0047-service-instances.md) — for a `Named`
  **base** whose family contains the executing copy (resolved from `wait: None` at
  lower/interp time, where both the target and `ctx.service` are known).
- **`SelfService` + `wait == Some(true)` ⇒ a validate-time hard error** (§5, not a silent
  flip). A `self` action defers and cannot complete until the current run has already
  returned (§6), so a `self` step can never wait on its own teardown — waiting would
  deadlock. The fault is loud, at load, with the `self`-can't-wait reason named.
- **`timeout` bounds any wait; on expiry the step fails** — it never wedges the daemon.
  The wait rides the same engine-owned, interruptible deadline the `run_cmd`/agent
  timeout drives ([ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)): a `Clock`
  wait that is also `StopToken`-aware, so a `timeout` wait is itself cancellable by a
  daemon shutdown. On expiry the step raises `Signal::Fault` like any other failed step —
  the same fallible-step contract [ADR-0033](0033-command-steps-as-fallible-operations.md)
  gives `run_cmd`. The ADR fixes the semantic (bounded wait → fault on expiry) and names
  the seam (`Clock`/`StopToken`); the exact wait primitive is the implementer's.

A `Named` action with `wait true` (the default) blocks the step until the supervisor
confirms the action completed — the service reached `Stopped` for a stop, was re-armed
for a restart, etc. — so a sequence like `afkd_stop db; afkd_start db_new` in one body
observes ordering. `wait false` fires-and-forgets: the control is enqueued and the step
returns.

> **Amendment (2026-07-09) — the reason moves, the verdict does not.** §5a specifies the
> confirmation channel this section assumes. Three corrections here:
>
> - **"waiting would deadlock" is false.** `Stop`/`Restart` dispatch flips the target
>   service's own `StopToken` (`supervisor.rs:977`), and for a `self` target that is the
>   *same* `Arc` the in-flight fire already carries as `ctx.stop` — the trigger hands
>   each run `with_stop(stop.clone())` (`trigger.rs:145`). A self-wait is woken by the
>   very stop it asked for. **`self` + `wait true` stays a validate-time hard error**,
>   on a corrected reason: the wait is **vacuous**, not deadlocking. The terminal edge it
>   would observe is the join of the thread that is waiting, so it can only ever resolve
>   `Interrupted`, never `Completed` (§5a's outcome vocabulary). A barrier that cannot
>   observe what it brackets is a lie in the config, and is rejected as loudly as before.
> - **The rule gains a twin.** `Named(<the executing service's own name>)` + `wait true`
>   is the same vacuity spelled differently, and becomes the same validate-time error (§8).
>   *(Amended 2026-09-06 — the twin gains a triplet.* Under
>   [ADR-0047 #8](0047-service-instances.md) a `Named` **base** addresses the whole
>   instance family, so a step running as `bosse+2` and naming `bosse` acts on a family
>   containing itself: the same vacuity a third way, and the reason the `wait` default
>   drops to false for every copy rather than only for the base. It needs **no new
>   validate case**: validation runs over the *authored* block, where the enclosing
>   service and the operand are both `bosse`, so the `Named(<own name>)` error above
>   already covers what an author can write. The family arm is reachable only at interp
>   time, on a copy.)*
> - **"the exact wait primitive is the implementer's" no longer holds.** It is decided in
>   §5a: a per-request ack handle woken through a `ctx.stop` child, driven by the same
>   `Clock` the `Sleep` step uses. [ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)
>   contributes the `timeout` **bound** only; it never signals early completion.
>
> The bounded-wait-then-`Signal::Fault` semantic is unchanged, and `timeout` is still
> only meaningful with a wait to bound: `timeout` alongside `wait false` (or on a `self`
> target, whose `wait` defaults `false`) stays dead config and stays a validate error.

---

## 5. Supervisor control channel + by-name registry (the core surface)

### The existing channel and registry

`dispatch_control` (`supervisor.rs:795`) already maps each `ServiceControl` onto the
`HashMap<String, Service>` registry, inside the supervisor's select loop:

- `Stop(name)` — flip that service's stop, drain, cleanup, park; **no-op if it is
  already `Stopping`/`Stopped`** (`supervisor.rs:802`).
- `Fire { name }` — route an operator fire signal to a running service's trigger
  (`supervisor.rs:833` → `Trigger::fire()` → the `FireGate`/`FireSlot` single slot); a
  no-op if there is nothing running to fire.
- `Start { name, recipe }` — re-arm from the retained spec; **a no-op unless the service
  is fully `Stopped`** (`supervisor.rs:846`).

### Mapping the four verbs

| Verb | `ServiceControl` | Edge behaviour (free from the existing guard) |
|---|---|---|
| `afkd_start <name>` | `Start { name, recipe: None }` | already-running ⇒ **no-op** (`Start` guard, `supervisor.rs:846`) |
| `afkd_stop <name\|self>` | `Stop(name)` | already-stopped ⇒ **no-op** (`Stop` guard, `supervisor.rs:802`) |
| `afkd_trigger <name\|self>` | `Fire { name }` | already-running ⇒ **max-1-pending** via the existing `FireGate` |
| `afkd_restart <name\|self>` | **new `Restart { name }`** | on a stopped target ⇒ **start it** (§below) |

> **Amendment (2026-09-06) — a `Named` operand is a family.** Under
> [ADR-0047 #8](0047-service-instances.md) the four verbs above send with
> `ControlScope::Family`, so a `Named` **base** dispatches once per live copy of that
> service — `afkd_trigger bosse` forces one run per copy — while `self` keeps
> `ControlScope::One`. The mapping table is unchanged: each member is dispatched as the
> very `ServiceControl` its row names, through the very guards it cites, and a service
> with no copies is a family of one. The waiting step's answer is the members' acks
> folded, ranked `Completed > Superseded > Interrupted > Undelivered > NoOp` — so a
> family in which nothing was running still narrates `no-op`.

`afkd_trigger` is **exactly the `t`-key path** (`fire_selected` → `ServiceControl::Fire`,
`interactive.rs:1089`), so "same as pressing `t`" and "max-1-pending already exists" are
satisfied by reuse — **no new queue**. Attempt accounting is the manual `m` marker
([ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)) inherited unchanged:
a `Fire`-driven run is an `m` run, byte-for-byte as `t`.

### Why `afkd_restart` needs a new `ServiceControl::Restart { name }`

A per-service restart *does* already exist — the `r` key: `Control::RestartSelected`
(`shell.rs:87`, bound at `shell.rs:1374`) dispatches at `interactive.rs:562` into
`restart_selected` (`interactive.rs:866`). But `restart_selected` does **not** add a
supervisor variant. For a **running** target it sends `ServiceControl::Stop(name)` and
records the name in a **front-end** `pending_restart` set on `ReloadState`
(`interactive.rs:894`); when the supervisor's stop-joiner posts `Event::Stopped(name)`
(`supervisor.rs:587`), the front-end re-arms via a `Start { recipe }`. For a
stopped/crashed target it sends `Start`. So "stop → re-arm on the `Stopped` edge" exists
— **but only at the app layer, driven by the interactive dashboard's `ReloadState`.**

That tracker is **unreachable from the headless `run` path** (no dashboard, no
`ReloadState`), where a lifecycle step may also fire `afkd_restart`. A naive
step-emits-"`Stop` then `Start`" instead **races**: `Stop` off-loads its join to a joiner
thread and marks the service `Stopping`, and `Start` is a no-op unless the service is
fully `Stopped` (`supervisor.rs:802`/`:846`) — so the eager `Start` lands during
`Stopping` and is dropped. That is *exactly* why `restart_selected` waits for the
`Event::Stopped` edge instead of sending both.

So the ADR specifies a supervisor-side **`ServiceControl::Restart { name }`** that
internalizes that same edge: dispatch flips the stop like `Stop`, and the joiner, on
`Event::Stopped`, **re-arms** instead of parking. On a **stopped** target `Restart`
**starts** it — the same re-arm path with nothing to drain first, matching what
`restart_selected` already does for a stopped card (§8). This carries the "re-arm on the
stop→join edge" **inside the supervisor**, so a headless lifecycle step gets a restart the
front-end tracker cannot provide. (The `r`-key path may later be simplified onto the same
variant, but that is not this ADR's change.)

### How a running step reaches the channel

Today the channel is created only on the interactive path (`interactive.rs:163`);
headless `run` attaches `None`, and the engine's interpreter has only **read-side**
observability — `RunContext.report: ReportHandle`
([`crates/engine/src/context.rs:92`](../../crates/engine/src/context.rs), builder
`with_report` at `:203`, defaulting to `ReportHandle::noop()`).

The decision: thread a **write-side control handle into `RunContext`**, the exact mirror
of the read-only `ReportHandle` — an optional `ControlSender` (or a thin engine-native
wrapper) that is a **no-op when absent**, so a `run`/`load` path with no supervisor
behaves byte-for-byte as today. A lifecycle step enqueues its `ServiceControl` onto the
**same channel `dispatch_control` drains**.

Crucially, for headless `run` (no TUI front-end) to still honour lifecycle steps, the
**supervisor constructs the channel internally** — it keeps a sender it seeds into each
run's `RunContext` — rather than depending on a front-end to create it. So a lifecycle
step works identically under `run` and `run -i`.

**Rejected:** folding a new observer event into the interactive drive loop (the shape
`restart_selected`'s re-arm already uses). That path exists **only** on the interactive
`ReloadState`/dashboard drive and would silently no-op lifecycle steps under headless
`run` — the same reason `afkd_restart` needs a supervisor-side `Restart`. The write-side
`RunContext` handle is chosen because it is symmetric with the read-side seam already in
the tree and works on both paths.

> **Amendment (2026-07-09) — "the one genuinely new piece" undercounts.** This section
> (and §10) claims the write-side handle plus `ServiceControl::Restart { name }` are the
> only new machinery, and that Stop/Start/Fire dispatch "already exists" untouched. That
> is true of the **fire-and-forget** surface, which has landed. It is **not** true once
> `wait: true` is honoured: the confirmation channel §4 assumes does not exist, and
> building it changes `ServiceState`'s `Stopping`/`Restarting` variants, `dispatch_control`,
> `finish_stop`, `drain_or_force`, and the control channel's item type. **§5a supersedes
> the untouched-pieces promise** and enumerates exactly what moves.
>
> The dispatch line refs above predate the `Restart` variant landing; their current homes
> are `dispatch_control` (`supervisor.rs:949`), the `Stop` guard (`:957`), the `Fire` arm
> (`:1010`), the `Start` guard (`:1029`), and `ServiceControl` itself (`control.rs:71`).
> `fire_selected` (`interactive.rs:1089`) has not moved.

---

## 5a. The completion (ack) seam for `wait: true` *(amendment, 2026-07-09)*

§4's `wait true` needs the supervisor to tell **one waiting step** that **one dispatched
command** reached its terminal state. Neither half of a step's context can carry that
today: `ControlHandle::send` is send-only over an `mpsc` (`control.rs:180`, `:137`), and
`ReportHandle` carries events *out* of the run to observers, not back to the step. Absent
a seam, a `wait true` + `timeout: None` step parks its service thread forever.

### The decision: a per-request ack handle, resolved on the edges that already exist

Two candidates were on the table. **Rejected:** a reply channel per name-carrying
`ServiceControl` variant. It churns every construction site (`interactive.rs`, the reload
path, `control.rs`'s own tests) for a field `Insert`/`AbortShutdown` would never carry,
and it makes the reply a property of the *command* rather than of the *request*.

**Chosen:** a wrapper on the channel, carrying an optional single-shot completion handle
that the supervisor resolves from the beats it already runs — synchronously inside
`dispatch_control`, or on the `Event::Stopped` (`supervisor.rs:372`) joiner edge that
`finish_stop` (`:869`) already services.

```rust
/// The channel item: `mpsc::Sender<ControlRequest>`, `Event::Control(ControlRequest)`.
pub struct ControlRequest {
    pub command: ServiceControl,
    pub ack: Option<AckSender>,   // `None` ⇒ fire-and-forget, today's every caller
}
```

*(Amended 2026-09-06 — as amended by [ADR-0047 #8](0047-service-instances.md) the
request carries a third field, `scope`, which says whether `command`'s name addresses one
service or its whole instance family. The snippet above is left as the record of what
this section decided. A `Family` request fans out at the head of `dispatch_control` into
one ordinary `One` dispatch per member, each with its own `AckSender`, and a short-lived
thread folds those acks into the caller's one — so not one arm below changes, and the
`acks` vec on `Stopping`/`Restarting` is reused unchanged.)*

`ControlSender::send(command)` keeps its signature and wraps with `ack: None`, so the
`t`/`r`/reload front-end paths do not churn. `ControlHandle` gains
`send_awaiting(command, &ctx.stop) -> Option<AckWaiter>`, returning `None` when detached —
a `wait true` step outside a supervisor proceeds without waiting, exactly as
`ControlHandle::noop()` already swallows sends (`control.rs:153`: an inert handle is
"never fatal").

### The ack primitive: a `ctx.stop` child, not a new deadline and not a new channel

The handle is modelled on the `FireGate`'s wake child (`fire.rs:130`), not on
[ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)'s deadline, because a step
already owns a `Clock` (`interp.rs:92`) and a `StopToken` (`ctx.stop`), and the whole
wake-then-disambiguate idiom exists in `wait_or_fire` (`trigger.rs:63`):

```rust
struct AckInner {
    outcome: Mutex<Option<LifecycleOutcome>>,
    wake: StopToken,          // a child of the waiting step's `ctx.stop`
}
pub struct AckSender { inner: Arc<AckInner> }   // supervisor side, single-shot
pub struct AckWaiter { inner: Arc<AckInner> }   // step side
```

- `AckWaiter::pair(&ctx.stop)` mints `wake = ctx.stop.child()` (`fire.rs:132`'s idiom), so
  a daemon shutdown cascades in and drains the wait.
- `AckSender::resolve(self, outcome)` stores the outcome, **then** flips `wake`.
- **`impl Drop for AckSender` resolves `Undelivered`.** This is what makes the seam
  *total*. A request can die without ever being dispatched: the drain's
  `Ok(Event::Control(_)) => {}` arm drops it (`supervisor.rs:844`), a closed channel hands
  it back inside the discarded `Err` (`control.rs:138`), and dropping the `services` table
  at run exit drops any parked acks. Every one of those paths must **release** the waiter
  rather than hang it, and `Drop` is the only place that can promise so.
- `AckWaiter::wait(clock, &ctx.stop, timeout) -> LifecycleOutcome` issues one
  `clock.wait(d, &wake)` when bounded, or a `MAX_WAIT`-capped loop (`schedule.rs:41`) when
  `timeout: None`, then disambiguates exactly as `wait_or_fire` does: read the outcome
  cell; if it is empty and `ctx.stop.is_stopped()` ⇒ `Interrupted`; if it is empty and the
  wait `Elapsed` ⇒ `TimedOut`.

The unbounded case rides `MAX_WAIT` rather than issuing one unbounded `Clock::wait`, so it
**inherits** the stop-responsiveness and suspend/resume properties of the wall-clock
triggers instead of re-deciding them. That one-minute cap answers
[ADR-0016](0016-watch-daily-hourly-triggers.md) §9's open "long-gap drift granularity"
question, and the const says so (`schedule.rs:38`). The ack wait
takes the same answer rather than inventing a second one. `FakeClock::wait`
(`testutil.rs:507`) already polls `stop.is_stopped()` under `Tick::UntilStop` and returns
`Elapsed` under `Tick::Elapsed`, so both the ack-arrives and deadline-expires paths are
deterministic in tests with **no new test machinery**.

### Terminal state, per verb

| Verb | "Completed" means |
|---|---|
| `afkd_stop` | the thread joined — its `cleanup` ran — and the service is parked `Stopped` |
| `afkd_restart` | **re-armed**: the fresh thread is spawned and its `init` has *begun* |
| `afkd_start` | as `afkd_restart` — re-armed, `init` begun |
| `afkd_trigger` | the fire was **delivered** to the trigger's `FireGate` — *not* that the forced run finished |

Two limits are deliberate and must not be read past. **`Completed` for `start`/`restart`
is *armed*, not *`init` finished*** — the supervisor's `rearm` (`supervisor.rs:896`) is
synchronous inside the select loop, but `service_armed` fires later, from the service
thread, after `init` succeeds. So `afkd_start db_new { wait }; run_cmd "psql db_new"` does
**not** guarantee `db_new`'s `init` brought the database up. Nothing this ADR promises is
lost: §4's motivating `afkd_stop db; afkd_start db_new` is served by the **stop**'s wait,
which does guarantee `cleanup` ran. Strengthening the edge to `service_armed` would thread
an `AckSender` through `arm()` into the service thread and force a second decision (does a
faulted `init` fault the *caller's* step?); it is named here as a possible future
amendment, not taken.

*(Amended 2026-12-05 — `afkd_start`'s `Completed` now resolves on the service thread once
`init` has returned: after `service_armed`, or after `service_crashed` when `init`
faulted. The `AckSender` rides `rearm` and `arm()` into the thread, as sketched above. A
faulted `init` does not fault the caller's step: the crash shows on the target as its own
`Crashed` state, and the start still completes. `afkd_restart` keeps the armed-only edge
described above.)*

**`wait` on `afkd_trigger` is a weak barrier** for the mirror-image reason: run completion
is reported by the service thread through `Reporter`, with no per-fire identity, so the
supervisor cannot observe it without a second, fire-scoped back-channel. Waiting on a
trigger confirms delivery, and its only observable effect beyond that is the narration
(`fired` vs `no-op`) — same-channel FIFO already orders the fire against later controls.
*Rejected:* defaulting `wait = false` for `Trigger` alone. That carves a per-verb hole in
§4's one clean default rule to save a channel round-trip, and it would make `wait true` on
a trigger look like it awaits the run. Documenting the limit is cheaper than a special case.

### Resolution table (command × state)

Read straight off today's dispatch guards — **the seam adds a back-channel; it does not
change one dispatch decision.**

| command | `Running` | `Stopping` | `Restarting` | `Stopped` | unknown name |
|---|---|---|---|---|---|
| `Stop` | → `Stopping`, `Completed` at the `Event::Stopped` edge | `NoOp` now | resolve the pending restart's acks `Superseded`; → `Stopping`, `Completed` at the edge (`supervisor.rs:985`) | `NoOp` now | `NoOp` now |
| `Restart` | → `Restarting`, `Completed` (= re-armed) at the edge | `NoOp` now | `NoOp` now | `rearm`, `Completed` now (`:1004`) | `NoOp` now |
| `Start` | `NoOp` now | `NoOp` now | `NoOp` now | `rearm`, `Completed` now | `NoOp` now |
| `Fire` | `trigger.fire()`, `Completed` now | `NoOp` now | `NoOp` now | `NoOp` now | `NoOp` now |

Every dispatch outcome acks — **a guard no-op resolves immediately as `NoOp`, it does not
hang.** The `unknown name` column is load-bearing, not defensive padding: a validated
operand can still name no runtime service — a service dropped by a reload, or a pool copy
retired out of the supervisor's table. It must resolve `NoOp` at once. (*Amended
2026-08-14 with ADR-0047's second amendment: `instances N` used to expand authored `foo`
into `foo_0`, `foo_1`, … so `afkd_stop foo` reached nothing at all. Copy 0 now keeps the
authored name, so that operand does reach a real service — copy 0. The suffixed copies
stay unaddressable from config: they name no authored service and are a hard
`UnknownService` at load, so they never reach this table.*)

### Outcome vocabulary → step `Flow`

```rust
enum LifecycleOutcome { Completed, NoOp, Superseded, Interrupted, Undelivered, TimedOut }
```

Only **`TimedOut` raises `Signal::Fault`**, under §4's bounded-wait rule and
[ADR-0033](0033-command-steps-as-fallible-operations.md)'s fallible-step contract. Every
other outcome **proceeds**, each with its own `OK` narration —
`(completed)` / `(no-op)` / `(superseded)` / `(stopping)` / `(not delivered)` — joining
today's `(queued)` for `wait false`. The three that could plausibly fault, and why they do
not:

- **`Interrupted`** proceeds because *shutdown is not a run failure* — the exact rule
  `Step::Sleep` already applies to a stop-interrupted wait (`interp.rs:962-965`).
- **`Undelivered`** proceeds because a control that reaches no supervisor is **inert, never
  fatal** — the contract `ControlHandle` already documents (`control.rs:153`).
- **`Superseded`** proceeds because the supersede is another actor's decision (an operator
  `s`, a `q`, another service's step). Faulting would let one service's stop turn an
  unrelated service's step into an error. *Rejected:* fault it.

### What the seam necessarily changes (superseding §5/§10)

- **`ServiceState`** (`supervisor.rs:299`) — `Stopping` and `Restarting` are field-less
  today; they become `Stopping { acks: Vec<AckSender> }` / `Restarting { acks: Vec<AckSender> }`.
  A `Vec`, not one slot: two services can each write `afkd_stop db { wait }`.
- **`dispatch_control`** (`supervisor.rs:949`) — every arm resolves or parks the ack.
- **`finish_stop`** (`supervisor.rs:869`) — drains the parked acks on the terminal edge,
  **after** that edge's own work, so `Completed` implies the park (or the re-arm) is done.
  The two edges differ and must not be blurred: the `Stopping` arm sets `Stopped` and emits
  `service_paused(true)` (`:875-876`); the `Restarting` arm calls `rearm` (`:880`), which
  emits `service_paused(false)` then `armed` and **never** `paused(true)` (`:894-895`).
- **`drain_or_force`** (`supervisor.rs:731`) — its `Restarting → Stopping` downgrade arm
  (`:790`) cancels a pending re-arm, so it resolves those acks `Superseded`.
- **the channel item type** — `ServiceControl` → `ControlRequest`, hence `Event::Control`.
- **`ServiceControl::Stop`/`Start`/`Restart`** — unchanged as *variants*, but no longer the
  thing on the wire.

**Invariant: the ack seam never blocks the select loop.** Resolution is either synchronous
inside `dispatch_control` (a guard no-op, a `Fire`, or a `rearm`) or deferred to the
**already existing** `Event::Stopped` beat. No new event, no new thread, and no join moved
on-loop. Only the one waiting service thread parks.

**The sharpest implementation hazard** is widening those two variants.
`std::mem::replace(&mut service.state, ServiceState::Stopping)` (`supervisor.rs:966`) is
the idiom in both the `Stop` and `Restart` arms: the placeholder must now be constructed
with the ack in hand, and the *returned previous state must be matched for its own acks*
before it is dropped. Get that wrong — silently drop a `Restarting`'s acks — and the waiter
still releases, as `Undelivered`. The bug is **quiet, not loud**. *Rejected alternative:* a
side `HashMap<String, Vec<AckSender>>` of pending acks. That re-introduces exactly the
two-name-keyed-maps-to-keep-in-sync hazard `Service` was created to remove
(`supervisor.rs:322-329`, the "m6 hazard"), and `ServiceState`'s own doc already argues the
state-not-side-table point for `Restarting` vs a `pending_restart` set.

### Proof obligations for the implementation

The purpose of this ADR is that the wait work has nothing left to invent. Behavioural,
drawn from the table above:

- a guard no-op (`afkd_stop` on a `Stopped` target; an unknown name) resolves immediately
  rather than hanging;
- `Stop` on a `Running` target resolves only after `cleanup` ran and the thread joined;
- `Restart` on a `Running` target resolves after the re-arm, and never emits `paused(true)`;
- a `Stop` landing on `Restarting` resolves the restart's waiter `Superseded`;
- a dropped request (the drain arm, a closed channel, table teardown) resolves `Undelivered`;
- `timeout` expiry raises `Signal::Fault`; a global stop resolves `Interrupted` and proceeds.

**Prose this amendment invalidates.** In each case the *verdict* the code reaches is
unchanged and only the *stated reason* is wrong, so it is safe to leave in tree for one
change — but it is not safe to leave **unlisted**, or the implementation reads a message
that looks fine and ships the old reason:

- `ConfigError::SelfWaitNotAllowed` — its `#[error(…)]` (`error.rs:684`) and `fix_note`
  (`:1128`) both say "the action runs after this body returns" (§6's disproven claim) and
  its doc comment (`:683`) says "waiting would deadlock" (§4's). Re-word all three onto the
  **vacuity** reason. `card_message` (`:986`, "cannot wait on itself") is reason-free and
  survives untouched — which is the tell that only the reason moves. The reword has a
  **test to update, not just a doc edit**: `error.rs:1718` asserts the `fix_note` verbatim
  (`:1714`, two lines up, asserts the surviving `card_message`).
- `ControlHandle::send` (`control.rs:178-179`) and `RunContext.control` (`context.rs:113-114`)
  — both assert §6's "dispatched on the next beat, after this fire returns" ordering.
  Re-word onto the corrected §6, using the wording `interp.rs:816-823` already carries.
- `ConfigError::LifecycleWaitUnsupported` **survives, narrowed** — against the instruction
  in its own doc comment (`error.rs:700`), which marks it "**Temporary.**" and to be deleted
  with §4's blocking wait. That instruction is wrong under this design:
  `wait true` becomes legal, but `timeout` + `wait false` is still dead config and this is
  its natural diagnostic. Left unsaid, the implementation obeys the stale comment and loses
  the check. *(As implemented: the narrowed variant is
  `ConfigError::TimeoutWithoutWait { step, line }` — the corrected message carried into the
  name, since with `wait true` legal the old name asserts the opposite of the truth and its
  `prop` field could only ever hold `"timeout"`. Same rejection, same `is_fatal`/`line()`.)*
- `interp.rs:810`'s "`wait`/`timeout` cannot be `Some` past validate in this release" and
  `validate.rs:563-569`'s "temporary" precedence comment both describe the staging, and go
  with it.

---

## 6. `self`: resolution, deferral, and drain/defer ordering

**Resolution — a requirement, not a wiring.** A `self` step must learn *which service it
runs inside*: the executing service's identity (name/handle) must be reachable from the
run env / exec context. The ADR states this as a firm requirement and leaves the
mechanism to the implementer — a field threaded onto `RunContext` alongside the control
handle, an exec-context handle, or similar. Two candidates are named; none is mandated,
because this is a requirement, not a wiring.

**Self actions must defer — never re-enter inline.** A `self` step runs *inside the very
`on_trigger` body being torn down*. It must **enqueue** the `ServiceControl` (Stop /
Restart / Fire against its own name) and **return**, letting the current fire complete.
Ground the ordering on the service lifecycle bracket
`init → trigger.drive(on_trigger …) → cleanup` (`supervisor.rs:896`) and its synchronous,
no-overlap drive loop: because the enqueued control rides the **same channel the select
loop drains**, the supervisor processes it on its **next beat after the run returns** —
the in-flight fire finishes (through `cleanup`), then the queued Stop/Restart/Fire is
dispatched (drain → cleanup → park, or re-arm, or one forced run). This is why `wait`
defaults `false` for `self` and `wait true` is rejected (§4): the action cannot even
begin until this run has returned, so there is nothing this run could coherently wait on.

An inline attempt would self-deadlock or re-enter the body mid-teardown — the same
self-membership hazard [ADR-0049](0049-afkd-self-update.md) §4 handled for
`afkd_restart` (its own service is in the drain set, so it sets intent and returns rather
than draining inline). The deferral here is the per-service analogue.

> **Amendment (2026-07-09) — the rule is right, the ordering argument is not.** "The
> supervisor processes it on its **next beat after the run returns**" is false, and the
> tree is split on it: `interp.rs:816-823` says so outright, while `ControlHandle::send`
> (`control.rs:178-179`) and `RunContext.control` (`context.rs:113-114`) still restate the
> claim above. **This ADR now backs `interp.rs`**, and those two doc comments are stale
> (§5a's proof obligations).
>
> The corrected reason: the select loop and the service thread are **concurrent**, so the
> supervisor is free to dispatch a queued `Stop(self)`/`Restart(self)` *while* the fire
> that enqueued it is still in flight. Nothing orders them. It is safe anyway, for a
> stronger reason than ordering: `dispatch_control` only flips the service's `StopToken`
> and off-loads the join to a joiner thread (`supervisor.rs:977`), and that token is read
> at the trigger's drive-loop boundary — so the in-flight fire always finishes through
> `cleanup`, and nothing re-enters the body. **Enqueue-and-return remains mandatory**; it
> is what keeps the step off the supervisor's loop, not what defers the dispatch.
>
> The `self` + `wait true` rejection therefore does **not** rest on "the action cannot
> even begin until this run has returned". It rests on vacuity: the very stop the step
> requests is the one that wakes its wait, and the terminal edge is this thread's own join
> (§4, §5a).

---

## 7. `afkd_stop self` = stop forever (state + reload)

`afkd_stop self` means **stop firing future triggers**, not merely abort this run. It
needs **no new persisted bit**: a permanently-stopped service is just an un-armed
`Stopped` park — the same state an operator `s`-stop or [ADR-0043](0043-service-autostart-property.md)'s
non-autostart seed state produces.

Reload never revives it. [ADR-0028](0028-cold-reload.md)/[ADR-0043](0043-service-autostart-property.md)
already establish that a reload does **not** auto-start a `Stopped` service — a *running*
service whose config moved is only marked `stale`, and `autostart` is **not** consulted
on reload. So "forever" falls out for free: a self-stopped service stays parked across
reloads until an explicit `afkd_start <name>` (or the `s` key) re-arms it. The ADR spells
this out precisely so the implementation does not add a redundant "self-stopped" flag:
the ordinary `Stopped` park + the existing no-revive-on-reload rule already deliver it.

---

## 8. Edge cases (each resolved)

- **`afkd_start <name>` already running → no-op.** The `Start` guard (`supervisor.rs:846`)
  is a no-op unless the service is fully `Stopped`.
- **`afkd_stop <name>` already stopped → no-op.** The `Stop` guard (`supervisor.rs:802`)
  is a no-op if already `Stopping`/`Stopped`.
- **`afkd_restart <name>` on a stopped service → start it.** The `Restart` re-arm path
  (§5) with nothing to drain first — never an error, matching `restart_selected` for a
  stopped card.
- **`afkd_trigger` on an already-running target → queue a run, max 1 pending.** The
  existing `FireGate`/`FireSlot` single slot (`fire.rs`) coalesces to at most one queued
  fire beyond the in-flight run. **No new queue.**
- **`afkd_trigger` accounting → the `t`/manual `m` marker exactly**
  ([ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)), inherited by
  routing through `ServiceControl::Fire` — the same path `t` uses.
- **`afkd_start self` → validate-time error.** A `self` start is nonsense (the executing
  service is already running); rejected statically (§3).
- **`self` + `wait true` → validate-time error** (§4) — the deferred `self` action can't
  wait on itself.
- **Unknown service name → validate-time `ConfigError`.** The name registry is known at
  load, so an unknown `<name>` operand faults statically — mirroring how unknown
  `in_sandbox` names are already a validate-time fault. A name resolvable only at runtime
  does not arise (the registry is static), but were it to, it would be a runtime error;
  the rule is stated for completeness.

**Where the validity rules live — validate-time, not parse-time.** Parse stays purely
structural (keyword + operand + optional prop bag). The three semantic rejections —
unknown service name, `afkd_start self`, `self + wait true` — are load-time
`ConfigError`s emitted by `validate`. This mirrors how unknown `in_sandbox` names and
break-in-parallel are already validate-time faults, and keeps the `RawService`-era name
registry available at the point of the check.

### Wait edges *(amendment, 2026-07-09)*

The `self` + `wait true` bullet above keeps its verdict and loses its reason (§4): the wait
is **vacuous**, not deadlocking. The seam adds these:

- **`Named(<the executing service's own name>)` + `wait true` → the same validate-time
  error.** Identical vacuity, different spelling; `afkd_stop foo { wait }` written *inside*
  service `foo` is `afkd_stop self { wait }`. `reject_bad_lifecycle_steps`
  (`validate.rs:543`) already iterates services with `svc.item` in hand, so the enclosing
  name is available — pass it down as `Option<&str>`, `None` for workflow bodies. Applies
  to all four verbs, for symmetry with the blanket `self` rule.
- **The blanket rule over-rejects `afkd_trigger self { wait true }`**, which would resolve
  `Completed` harmlessly (a fire delivers to its own gate). Kept blanket anyway: a self-fire
  wait is vacuous in a second sense — it can only ever report `Completed` — and one rule
  beats a carve-out.
- **The own-name rule over-rejects an instanced service.** `service foo { instances 2 }`
  authors as `foo` and runs as `foo`/`foo+1`, so `afkd_stop foo { wait true }` inside the
  body reaches copy 0 — itself, from copy 0's thread, and another copy's sibling from
  copy 1's — yet validate rejects it as a self-wait, because validate only ever sees
  authored names (`model.rs:194-200`). Accepted: the alternative is a registry that knows
  about instance expansion at validate time, which does not exist. *(Amended 2026-08-14
  with ADR-0047's second amendment: the operand used to reach no runtime service at all,
  which was the original reason for calling the config pointless.)*
- **A workflow body cannot be checked for the own-name rule.** `run_workflow` bodies are
  reachable from any service, so the executing service is not statically known
  (`validate.rs:549-553` has no owner to pass). A `wait true` on the calling service's own
  name inside a workflow slips past validate and is vacuous at runtime, bounded by
  `timeout`. Documented, not closed: closing it needs a call graph, and a workflow is
  already the one place `self` cannot be resolved statically either.
- **`timeout` without a wait is dead config.** Legal only with `wait true` (explicit, or
  the `Named` default); a validate error with `wait false` and on a `self` target (whose
  `wait` defaults `false`). This *narrows* today's blanket rejection — see §5a's proof
  obligations, where the variant survives rather than being deleted.
- **`timeout: None` is unbounded but never wedges the daemon.** The select loop never
  blocks (§5a's invariant); only the one waiting service thread parks, and it is released
  by the run's `StopToken` (`Interrupted`), by the ack's `Drop` (`Undelivered`), or by the
  second interrupt's `kill_all`.
- **A `wait true` inside `cleanup` is always vacuous.** `cleanup` runs under an
  already-flipped stop (`supervisor.rs:1091-1098`), so the wait returns `Interrupted` at
  once — exactly as a `sleep` there does. Stated so nobody writes a barrier in `cleanup`.
- **`wait` is not needed to order dispatch.** The controls ride one FIFO channel, so
  `afkd_trigger x; afkd_stop x` is already ordered. `wait` orders **terminal states**,
  which is why `afkd_stop db; afkd_start db_new` needs it: the two commands name different
  services, and only the *stop's completion* gates the start.
- **A wait cycle is the one real deadlock, and it is not statically detectable.** `A` waits
  on `stop b` while `B` waits on `stop a`: neither thread returns, neither joins, neither
  ack resolves. Bounded only by `timeout`, released by `q`. Named, not prevented.

---

## 9. Config migration (`~/.afkd` + in-repo)

The rename is a hard break (§2), so **every** existing use of the bare daemon `afkd_restart`
must migrate to `afkd_quit_and_restart` or it fails at load. This ADR calls the migration
out; the implementation performs it.

**Operator configs under `~/.afkd/` (not in this repo).** An operator's
`run { afkd_restart }`, such as the one in ADR-0049's `afkd_selfrestart` service, breaks
on the rename: **grep all of `~/.afkd/` for `afkd_restart` and rewrite each** to
`afkd_quit_and_restart`.

**In-repo shipped example.** `examples/gallery/20-self-update.conf` line 46 has
`run { afkd_restart }` (plus comment references at lines 11–13). It breaks on the rename
identically and must be rewritten.

**In-repo code blast radius for the rename** (the implementation's work, *not* this
ADR's edits) — a non-exhaustive `grep for AfkdRestart` pointer, since the rename touches
the keyword/model/engine/serializer sites and their tests:

- keyword + model: `grammar.rs:83`/`:1542`, `model.rs:160`;
- engine dispatch + label: `interp.rs:735` and `interp.rs:155`;
- serializer arm: `grammar.rs:5854`;
- step-walk match arms: `app/src/lib.rs:2016`, `consts.rs:614`;
- doc comment on the exec target: `app/src/paths.rs:78`;
- tests: `app/tests/config_corpus.rs:210`/`:271`, `grammar.rs:5640`,
  `engine/src/interp.rs:2084`, `crates/cli/tests/e2e_interactive.rs:297`.

**Do not rewrite [ADR-0049](0049-afkd-self-update.md) itself** — it is the historical
record of the daemon step under its original name; its `RestartSelected` reference is
accurate, not stale (§5).

---

## 10. Consequences / alternatives

- **Reuses the control seam + registry + `FireGate` wholesale.** The only genuinely new
  machinery is the write-side `RunContext` control handle (mirroring `ReportHandle`), the
  `ServiceControl::Restart { name }` variant, and one `Step` variant + the keyword set.
  Everything else — Stop/Start/Fire dispatch, the by-name registry, the max-1-pending
  slot, the `m` accounting, the "reload never revives a `Stopped` service" rule — is
  already in the tree.
- **The step→channel write-side seam is the one new piece and the most likely pushback.**
  Mitigated by modelling it precisely on the existing read-side `ReportHandle` seam
  (optional, no-op by default, threaded on `RunContext`) and by the supervisor owning the
  channel so headless `run` honours lifecycle steps. §5 records why the observer-fold
  alternative fails headless — the decision is defended, not hidden.
- **A hard-break rename could surprise an operator on the old name.** Mitigated by the
  loud missing-operand fault with a did-you-mean pointing at `afkd_quit_and_restart`, and
  by the migration call-out (§9) covering both `~/.afkd/` and the in-repo gallery example.
- **Rejected alternatives:** a silent alias for the old `afkd_restart` name (§2 — leaves
  two spellings, re-introduces the confusion); four separate `Step` variants (§3 — needless
  match-arm churn for verbs that differ only in the emitted control); parse-time semantic
  checks (§8 — the registry-aware checks belong at validate-time); an observer-fold for the
  step→channel seam (§5 — no-ops under headless `run`); and a new pending-run queue for
  `afkd_trigger` (§5/§8 — the `FireGate` slot already gives max-1-pending).

> **Amendment (2026-07-09) — bullet 1 is true only of the fire-and-forget surface.**
> "Everything else — Stop/Start/Fire dispatch, the by-name registry, the max-1-pending
> slot, the `m` accounting … — is already in the tree" holds for the surface that has
> landed, and **fails for `wait: true`**. Honouring the wait needs a completion
> back-channel that does not exist, and §5a spells out the cost: `ServiceState::Stopping`
> and `Restarting` grow an `AckSender` vec, `dispatch_control` and `finish_stop` resolve
> or park each ack, `drain_or_force`'s `Restarting` downgrade supersedes them, and the
> channel carries a `ControlRequest` wrapper rather than a bare `ServiceControl`. The
> **dispatch decisions** are still untouched — every guard's verdict is exactly today's —
> and the registry, the `FireGate`, the `m` accounting, and the reload rule genuinely are
> reused as claimed. What this ADR got wrong is the *breadth* of "everything else", not
> its spirit.
>
> Two further rejected alternatives, recorded by §5a: a reply channel bolted onto each
> name-carrying `ServiceControl` variant (churns every construction site for a field
> `Insert`/`AbortShutdown` never carry), and a side `HashMap<String, Vec<AckSender>>` of
> pending acks (re-introduces the two-maps-in-sync "m6" hazard `Service` exists to remove).

---

## 11. `afkd_queue` — a lane's width from a body *(amendment, 2026-09-05)*

§3 enumerates the **per-service** verbs; `afkd_reload` (ADR-0028) later joined `afkd_quit`
as a second daemon-wide one on the same "breadcrumb to the front-end" seam. `afkd_queue`
is a third daemon-wide verb on that seam, and the first whose subject is neither afkd
itself nor one service but a **shared lane**:

```conf
queue build { parallelism 3 }

service release {
  trigger none
  run {
    afkd_queue build { parallelism 1 }   # hold the lane down for the swap
    run_cmd "./scripts/swap-release.sh"
    afkd_queue build { parallelism 3 }   # and put it back
  }
}
```

**Shape.** §3's operand-plus-same-line-bag shape, with the lane's own declaration bag
rather than `{ wait; timeout }`. `parallelism` is **required** — a step has nowhere to
print a number to, so a bagless `afkd_queue build` would be a read form that could not
mean anything, and is a load fault. Parse stays purely structural (§8): the operand
resolves against the declared queues at validate, through the very path the service
`queue NAME` property uses, so a typo is caught at load with the nearest declared lane
and the canonical qualified name is stamped back onto the step; the width is
range-checked there too (`1..=MAX_QUEUE_PARALLELISM`), cited at the step's own line.
*The band is now `0..=MAX_QUEUE_PARALLELISM`; `0` is a declared pause rather than a
fault. Kept as written for the record of what the step accepted when it was decided.*

**Why this one applies inline where `afkd_quit` and `afkd_reload` breadcrumb.** Both of
those defer because acting inline would be reentrant: `afkd_quit` would block on a drain
its own service is a member of, and `afkd_reload` would swap the world underneath the
body running it. Neither hazard exists here. Setting a width takes the slot's own state
lock for the length of a `usize` write and a `notify_all`; a running body holds a
queue *guard*, not that lock, so a service on lane `build` narrowing `build` cannot
deadlock against itself, and the guard it already holds is untouched by the narrowing.
The step therefore applies and returns, with no `wait` bag and nothing to time out.

**The one ordering fact.** The change is immediate and in memory only — a restart, or any
reload, puts the declared width back — and there is **no scope guard**: a body that widens
a lane and then ends leaves the lane wide. That is the point (it is how `trap`-style
pairing is written), but it means an aborted body can leave a width behind until the next
reload. The docs and `gallery/23` say so rather than inventing a scope the DSL has no
shape for.

**Rejected**, all for the reason that a lane's width is *absolute* on every other surface:
a read form (§ above), a `parallelism +1` delta (two bodies racing would stack), a scope
guard restoring the previous width at body end (pairing is the author's, written as two
steps), a config write-back, and minting a lane an operand names but no `queue` declares.

---

## Relates

- **[ADR-0007](0007-config-dsl-revision.md)** — the `value := atom+` production the
  operand reader reuses, and the optional same-line prop-bag shape.
- **[ADR-0016](0016-watch-daily-hourly-triggers.md)** — its §9 long-gap-drift question is
  answered by `MAX_WAIT`'s one-minute cap on a single `Clock::wait` (`schedule.rs:41`);
  §5a's unbounded (`timeout: None`) ack wait rides that cap rather than re-deciding
  stop-responsiveness across suspend/resume.
- **[ADR-0026](0026-service-control-seam.md)** — the `ServiceControl` channel and the
  quit/drain machine this surface reaches, and that `afkd_quit_and_restart` reuses. §5a
  wraps that channel's item in a `ControlRequest` to carry the completion ack.
- **[ADR-0028](0028-cold-reload.md)** — the by-name registry and the "reload never
  auto-starts a `Stopped` service" rule that makes `afkd_stop self` survive a reload.
- **[ADR-0033](0033-command-steps-as-fallible-operations.md)** — the fallible-step
  contract a `timeout`-expired wait raises its fault under.
- **[ADR-0037](0037-run-cmd-timeout-and-escalation-grace.md)** — the bounded, stop-aware
  deadline the `timeout` **bounds** a wait with. It never signals early completion, so it
  is not the wait primitive; §5a's ack handle is (a `ctx.stop` child, woken by the
  supervisor).
- **[ADR-0043](0043-service-autostart-property.md)** — the parked `Stopped` seed state
  `afkd_stop self` reuses.
- **[ADR-0049](0049-afkd-self-update.md)** — the nullary daemon `afkd_restart` step this
  ADR renames to `afkd_quit_and_restart`.
- **[ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)** — the `m` manual
  marker `afkd_trigger` inherits from the `t`-key path.
