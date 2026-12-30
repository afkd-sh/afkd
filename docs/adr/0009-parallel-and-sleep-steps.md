# ADR-0009 — Parallel and sleep workflow steps

Status: accepted; **implemented**. Two new workflow steps — `in_parallel` (concurrent
execution of a step block) and `sleep` (a bounded, interruptible delay) — plus the one
runtime change both depend on: making the cooperative-stop and clock seams reachable
inside the step interpreter.

Scope: an addition to the step vocabulary (ADR-0005 decision 5). It introduces two
`Step` variants, their grammar, and their interpreter handling. It **consumes**
ADR-0007's DSL (the trailing-`{}` scoping concept, value-on-keyword) and the ADR-0005
concurrency/shutdown machine; it changes neither. It names no vendor and adds no
provider.

---

## 1. Context — the problem

Workflow steps run **strictly sequentially**, front to back, on the single thread
that drives a run (`Interpreter::run`: the first `Break`/`Fault` ends the sequence,
else `Proceed`). Two capabilities are missing:

- **Concurrency within a run.** Genuine fan-out — run several independent commands
  or sub-workflows at once and wait for all — has no expression. The only
  concurrency today is *above* a run: one OS thread per service (ADR-0005). (At the
  time of writing the Trello trigger also fanned out across cards within a service;
  that per-service concurrency was since removed — a service now works one card at a
  time.) Inside a single `run_once` everything is serial.
- **Delay.** There is no way to wait between steps — the missing piece in the retry
  idiom (`repeat N { … if "cargo test" { break } }` retries *immediately*; real
  pipelines want backoff, or to let an external effect settle).

Both are small, both are imperative leaf/scoping steps, and both surface the **same**
runtime gap (§8), so they are decided together.

Non-goals (explicitly deferred — §10): dynamic fan-out over a runtime list, a
step-level concurrency cap, and a poll-until-condition (`wait_until`) construct.

---

## 2. Decision — `in_parallel` runs its child steps concurrently

A new scoping step whose direct children execute **concurrently**, joining when all
finish:

```
steps {
  in_parallel {
    run_cmd "build-frontend.sh"
    run_cmd "build-backend.sh"
    run_workflow lint_pass
  }
}
```

`Step::InParallel { body: Vec<Step> }` — one keyword, **no value, no block options**,
the same shape as `worktree`/`repeat`/`if` minus the value. It needs no lexer change:
the trailing-`{}` block is the existing ADR-0007 grammar.

The name is **`in_parallel`**, not `parallel`: it reads as an instruction about *how*
the body runs ("do these in parallel"), where a bare `parallel` reads as a dangling
noun. Consistency with the bare-keyword family (`if`/`repeat`/`worktree`) is weak —
`worktree` is already not a verb — and clarity of intent wins.

---

## 3. Decision — a branch is a single step; no concurrency cap

**Each direct child of `in_parallel` is one concurrent branch.** A branch that needs
to be a *multi-step* pipeline is expressed by extracting it to a named workflow and
invoking it:

```
in_parallel {
  run_workflow build_frontend     # each is an ordered sub-sequence,
  run_workflow build_backend      # run concurrently with the others
}
```

This reuses `run_workflow` rather than inventing a `branch { … }` sub-grammar.

**There is no concurrency cap and no config block on `in_parallel`** (no
`parallelism N`, no nested `steps { }` wrapper). The branches are written literally
in the config, so their count is whatever the author typed — a cap would only
matter for *dynamic* fan-out over a runtime list, which is deferred (§10). A cap, if
ever needed, is a backward-compatible optional value on the keyword
(`in_parallel N { … }`, mirroring `repeat N`), so omitting it now costs nothing
later. Keeping `in_parallel` a flat, optionless block is the smallest thing that
works.

---

## 4. Decision — fail-fast join, siblings cancelled

The block's outcome follows the sequential loop's "first `Fault` ends it," extended
to N branches:

- All branches `Proceed` → the block yields `Signal::Proceed`.
- A branch yields `Signal::Fault` → **cancel the remaining branches** and yield that
  fault as the block's signal. First fault wins; cancellation is cooperative (signal
  the run's `StopToken`, §8) so in-flight work winds down rather than being abandoned
  mid-write. (The hard-kill path is unchanged: the supervisor's second-interrupt →
  `ProcessGroups::kill_all` still backs every spawn.)

This is the same `std::thread::scope` + `scope.spawn` + join shape the Trello
trigger already uses to fan `run_unit` across cards (`crates/trello/src/trigger.rs`),
applied one level down — fanning *steps within a `run_once`* instead of *units within
a `drive`*. `scope` lets each branch borrow `&RunContext` without `Arc`; the `Worker`
seam is already `Sync` for exactly this reason.

---

## 5. Decision — `break` inside `in_parallel` is a load-time error

`Break` is the signal a body sends its enclosing `Repeat` (ADR-0005 / the interp
loop absorbs it there). Crossing an `in_parallel` boundary with `break` is
incoherent — there is no loop for it to target, and "break out of a concurrent
sibling" has no meaning. The parser/validator **rejects a `break` lexically inside an
`in_parallel` body** (one not enclosed by a `repeat` *within* that body) with a
`ConfigError` carrying the source line, in the same diagnostics path as `StrayComma`.

---

## 6. Decision — `in_parallel` is uniform over step kinds

`in_parallel` does not special-case what sits in a branch — `run_cmd`, `run_agent`,
`run_workflow`, a nested `worktree`, etc. are all just steps it runs concurrently.

In particular, running two `run_agent` branches against the **same working
directory** (where they may clobber each other's edits, git state, or build
artifacts) is **the config author's concern, not the engine's**. The safe pattern —
per-branch isolation — is already expressible (`in_parallel { worktree from main {
run_agent … } worktree from main { run_agent … } }`), and isolation primitives are
ADR-0008's job. The engine adds no detection, no gating, and no warning here, exactly
as it does not police what an author writes in a `run_cmd`. This keeps `in_parallel`
a single, uniform concept.

---

## 7. Decision — `sleep` is a bounded, shutdown-interruptible delay

A leaf step that pauses the sequence for a duration:

```
repeat 5 {
  run_cmd "deploy.sh"
  if "curl -sf localhost/health" { break }
  sleep 10s
}
```

`Step::Sleep { dur: Duration }` — value-only, no block. The duration reuses the
existing parsed `Duration` type (`15m`/`30s`/`1h`, as `timeout`/`poll_interval`/
`every` already use), so there is no new value syntax.

**It must not block shutdown.** A `sleep` runs on the thread driving its run, so by
the threading model it already cannot block other services, other Trello cards, or
other `in_parallel` branches (each is its own thread); it blocks only its own
sequence, which is the point. The one real hazard is **graceful drain**: the
supervisor's first interrupt broadcasts `stop()` and drains by *joining* the run
threads without killing children, so a thread parked in a naive `std::thread::sleep`
would stall graceful shutdown for the full duration and force a second-interrupt
hard kill.

Therefore `sleep` is implemented through the **`Clock::wait(dur, stop)` seam** — the
same interruptible wait the interval trigger uses — built on `StopToken`
(`Mutex<bool>` + `Condvar`; `stop()` flips it and `notify_all`s, waking any waiter
the instant it fires). Never `std::thread::sleep`. Going through the `Clock` seam
also means `FakeClock` drives it in tests — sleep tests do not actually sleep.

A stop-interrupted wait yields **`Signal::Proceed`**, not `Fault`: a shutdown is not
a run failure. The sleep simply stops waiting early and lets the sequence continue to
wind down (graceful drain does not abort in-flight work; the forced-kill path handles
"taking too long").

---

## 8. Decision — thread `StopToken` and `Clock` into the interpreter

This is the one runtime change both features share. The `Interpreter` today holds
`worker, commands, fs, worktrees, process, workflows, agents` — it has **no
`StopToken` and no `Clock`**. Those live at the trigger/supervisor level and reach a
run only as far as the `StepsRunner::run_once(&RunContext)` boundary; `RunContext`
carries `working_dir`, `scratch_dir`, `run_token`, `extra_env` and no stop flag.

But §4 needs a `StopToken` to cancel siblings, and §7 needs both the `StopToken` and
the `Clock` to wait interruptibly. So:

- **Make the run's `StopToken` reachable inside the interpreter**, threaded via
  `RunContext` (it is per-run state, alongside `run_token`) — so a step can both
  *observe* stop (cooperative cancellation) and *signal* a scoped child stop
  (sibling cancellation in §4).
- **Make the `Clock` seam reachable to the interpreter** for `sleep` — as an
  interpreter seam (alongside `worker`/`commands`/`fs`), the same shape as the other
  seams.

Do it **once**: both steps pull the same plumbing, which is the main argument for
landing them together rather than bolting `sleep` on alone. No new seam *kind* is
introduced — `Clock` and `StopToken` already exist; they are merely routed one level
deeper.

---

## 9. Crate placement

| Concern | Home |
|---|---|
| `in_parallel`/`sleep` parse, `break`-in-parallel rejection, `Step` variants | `afkd-config` |
| concurrent join + fail-fast cancellation; interruptible `sleep`; `StopToken`/`Clock` routed into the interpreter (via `RunContext` + an interpreter seam) | `afkd-engine` |

No provider crate is touched; the feature names no vendor. `config` gains two
keywords and one validation rule; `engine` gains two `run_step` arms and the seam
plumbing of §8.

---

## 10. Phasing

- **Slice A (prerequisite)** — §8: route `StopToken` and `Clock` into the
  interpreter. No behavior change; a standalone improvement (steps become
  stop-aware). Unblocks both features. Ends green + SoC critique.
- **Slice B** — `sleep`: grammar, `Step::Sleep`, `Clock::wait`-based handling,
  `FakeClock` tests including stop-mid-sleep.
- **Slice C** — `in_parallel`: grammar, `break`-in-parallel rejection, scoped-thread
  join with fail-fast sibling cancellation.
- **Deferred** — dynamic fan-out over a runtime list; a step-level concurrency cap
  (`in_parallel N { … }`); `wait_until "cmd" { timeout …; every … }` (poll until a
  condition holds) — revisit only if real configs show hand-rolled
  `repeat { … if {break}; sleep }` polling loops.

---

## 11. Open questions

- **`break` reach across nested `repeat` inside `in_parallel`.** A `repeat` *inside*
  an `in_parallel` branch is a legitimate enclosing loop, so `break` within it is
  fine; only a `break` that would escape *past* the parallel boundary is the error
  (§5). Confirm the validator scopes the check to the nearest enclosing loop, not the
  whole `in_parallel` subtree.
- **Aggregating multiple simultaneous branch faults.** §4 takes the first fault and
  cancels the rest; if several branches fault near-simultaneously their messages are
  dropped. Confirm first-fault-wins is acceptable for diagnostics, or whether the
  block should collect and summarize.
- **`sleep` granularity vs. stop latency.** `Clock::wait` wakes immediately on stop,
  so there is no polling granularity to tune — confirm the real `Clock` impl honors
  that for arbitrarily long durations (no internal sub-wait that re-arms).

---

## 12. Consequences

- **Two small, uniform steps.** `in_parallel` is one optionless scoping variant that
  doesn't care what it runs; `sleep` is one value-only leaf. Neither adds a provider
  or a vendor name.
- **The proven concurrency shape is reused, not reinvented** — `in_parallel` is the
  Trello fan-out (`thread::scope` + bounded cancellation) one level down.
- **Shutdown stays responsive** — `sleep` and sibling-cancellation both ride the
  existing `StopToken`/`Clock` interruptible-wait, so graceful drain is never blocked
  by a sleeping or losing branch.
- **Isolation stays the author's contract** — `in_parallel` adds no filesystem
  policing; safe concurrent agents compose with `worktree` (and, later, ADR-0008
  `sandbox`).
- **Cost** — one prerequisite refactor (route `StopToken`/`Clock` into the
  interpreter, §8), shared by both steps and a standalone hygiene win.
