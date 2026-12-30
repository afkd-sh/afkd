# ADR-0005 — Agentic runtime: worker, interpreter, supervisor, triggers

Status: accepted (Phase 2 — agentic core, design slice)

Scope: this ADR is **design only**. It decides the concurrency model, crate/module
placement, the seams, and the runtime behaviour for the slice that makes `run`
actually drive services. Implementation is split into later slices; this records
the contract every one of them honours.

## Context

ADR-0001 built the *deterministic shell*: config load/validate, the `Worker` trait
seam plus `MockWorker`, and a thin binary. It deferred two things to "the
concurrency slice": whether `Worker::run` becomes async, and where the supervisor
lives. This ADR closes both, and designs the whole agentic core from its four
parts:

- The supervisor — services as independent long-lived loops; a thin supervisor;
  interval = *interruptible wait → run once → wait*; SIGINT first=graceful /
  second=forced; per-agent deadline; how subprocesses are tracked.
- Worker execution — the step interpreter, all step kinds, the `run_agent` →
  `claude` invocation, deadline + turn-limit, fault propagation.
- The Trello trigger — the card-board trigger (next slice) that must slot behind
  the same trigger seam designed here.
- Integrations — the only outside touchpoints are the card board, the `claude` CLI
  worker, and local VCS commands. No chat/messaging integration.

Principles applied (from ripgrep, *not its layout*): thin binary over real
libraries; a one-way acyclic crate DAG with small focused modules; trait seams at
every boundary that touches the outside world; `thiserror` in libraries / `anyhow`
at the binary top; no `unwrap()` on fallible paths outside tests. **ripgrep itself
is fully synchronous — OS threads + `crossbeam-channel`, no async runtime** — which
is direct evidence for decision 1 below.

### Verified facts about the real `claude` CLI

Checked with `claude --help` (v2.1.168) — flag names are **not**
guessed:

| Need (spec vocabulary)        | Real flag                                                                 |
|-------------------------------|---------------------------------------------------------------------------|
| run prompt non-interactively  | `-p` / `--print`                                                          |
| structured single result      | `--output-format json`                                                    |
| model                         | `--model <name>`                                                          |
| effort level                  | `--effort <low\|medium\|high\|xhigh\|max>`                                |
| permission mode               | `--permission-mode <acceptEdits\|auto\|bypassPermissions\|default\|dontAsk\|plan>` |
| extra granted directory       | `--add-dir <dir>` (repeatable)                                            |
| the prompt, verbatim          | trailing positional `[prompt]` (`claude [options] [prompt]`)             |
| max turns                     | **no flag exists in 2.1.168** — see Open Question 1                       |

The prompt is the final positional argument; because we spawn **without a shell**
it is safe unescaped. `--output-format json` prints one JSON envelope whose
`subtype` / `is_error` fields carry the success-vs-turn-limit distinction the
interpreter needs (see "Result classification").

> **Amendment (2026-07-28) — `--permission-mode default` was renamed `manual` in
> 2.1.220.** The choice list the CLI advertises is now `acceptEdits`, `auto`,
> `bypassPermissions`, `manual`, `dontAsk`, `plan` — `default` is gone from it, but is
> **still accepted** as an undocumented alias for the same posture (both report
> `permissionMode = default` at `system/init`). afkd's `PERMISSION_MODES`
> (`crates/claude/src/settings.rs`) takes `manual` alone, since
> [ADR-0069](0069-no-backward-compat-before-1.0.md) keeps no alias. The
> 2.1.168 row above is left as-is: it is a dated record of what `--help` said then,
> not a live claim.

## Decision 1 — Concurrency model: OS threads + channels (not async/tokio)

**We use blocking OS threads coordinated by channels and a fake-able clock. We do
not adopt tokio.** The `Worker` trait stays **synchronous** — uncoloured.

Weighed against the actual requirements:

| Requirement                          | Threads + channels                                                                 | tokio |
|--------------------------------------|------------------------------------------------------------------------------------|-------|
| interruptible interval wait          | `recv_timeout` on a stop channel → `Elapsed` / `Interrupted`                        | `select!` over `sleep` + cancel token |
| per-agent deadline race              | reaper thread waits the child, sends on a channel; caller `recv_timeout(deadline)`  | `tokio::time::timeout` |
| concurrent service loops             | one OS thread per service (cardinality is a handful, not thousands)                 | one task per service |
| SIGINT first/second                  | `signal-hook` iterator thread → `SignalSource` events                               | `tokio::signal` |
| subprocess **process-group** kill    | `setpgid` at spawn + `killpg` escalation via `nix` — **identical work either way**  | same `nix` calls; tokio does not help |

Why threads win *for this problem*:

1. **The workload is low-cardinality I/O supervision**, not high-throughput
   connection multiplexing. A few service loops, each mostly asleep, each owning
   one blocking child at a time. Threads are cheap here; async's payoff (massive
   concurrency on one thread) does not apply.
2. **No trait colouring.** Async would force `Worker::run` to be `async fn` (or
   `#[async_trait]`), which ripples into `MockWorker`, every existing worker test,
   and every caller — re-opening a seam ADR-0001 already shipped. Sync keeps the
   seam, `MockWorker`, and the existing worker tests intact. The only worker change
   is enriching the *outcome type* (below), not the trait shape.
3. **Process-group signalling is the same code either way.** The genuinely hard
   part — `setpgid`/`killpg`/escalation — is `nix`/libc work that an async runtime
   neither simplifies nor provides. Async would add a runtime dependency and buy
   nothing for the part that is actually hard.
4. **Precedent + simplicity.** ripgrep solves a *more* concurrent problem with
   threads + `crossbeam-channel` and no async. Determinism in tests is easier: a
   fake `Clock` and scripted `SignalSource` need no runtime, no `block_on`, no
   time-advancing executor.

Crates: `crossbeam-channel` (channels / `recv_timeout`), `nix` (`setpgid`,
`killpg`, signals), `signal-hook` (SIGINT delivery). Linux-only is fine.

## Decision 2 — Crate/module placement: a pure engine + an effectful host

SoC is the top priority, so we **enforce the pure/effectful split at
the crate boundary**, not by module discipline. Two new crates extend the existing
one-way DAG. Ports (trait seams) are defined by the **engine**; adapters (real
processes/fs/git/signals) live in the **host** — classic ports-and-adapters, where
the dependency arrow physically prevents effectful code leaking into the
interpreter.

```
afkd-config  ──▶  afkd-worker  ──▶  afkd-engine  ──▶  afkd-host  ──▶  afkd-app  ──▶  afkd (bin)
   (root)            (pure seam)        (pure control      (real adapters)     (wiring/          (thin shell)
                                         flow + ports)                          façade)
```

Arrows = "depends on". Acyclic, one-way; no crate reaches back up. `afkd-config`
stays free of all runtime concerns.

### `afkd-worker` (refined, still the pure seam)

Keeps the **synchronous `Worker` trait**, the task value type, and `MockWorker`.
Two refinements:

- **Enrich the outcome** from `WorkerOutcome { success, output }` to a
  classification the spec actually needs:
  ```rust
  pub enum RunOutcome {
      Finished,            // result subtype = success
      Unfinished,          // stopped at the turn limit
      NoReply,             // undecodable / no result / unmappable settings
      CutShort,            // deadline fired; process group was killed
  }
  ```
  `MockWorker` scripts `RunOutcome`s (including `CutShort`) so the interpreter's
  "anything but `Finished` faults" policy is unit-tested with **no real timing**.
  This is in-crate churn only; the trait *shape* is unchanged.
- **Move the real `ClaudeCliWorker` out of this crate** into `afkd-host`. ADR-0001
  parked a `NotImplemented` stub here; that placement is **superseded**: the real
  worker spawns processes, owns a process group, and races a watchdog, so it
  belongs with the other effectful adapters and must not drag `nix`/process
  concerns into the pure seam crate. `afkd-worker` keeps only the trait + values
  + mock.

### `afkd-engine` (new) — pure control flow + port definitions

No `std::process`, no real fs/git, no signals. Everything outside is a trait it
*defines*; everything timing-related goes through a `Clock` it can fake.

Modules:
- `context` — `RunContext { working_dir, scratch_dir, run_token, extra_env }` and
  the scratch-dir sugar expansion / prompt resolution (via the `FileSystem` port).
- `interp` — the **step interpreter**: the `Signal { Proceed, Break, Fault }`
  enum, the sequence runner ("first break/fault ends the sequence"), and every
  step kind (decision 5). Pure: it only calls ports.
- `ports` — the seams the host implements:
  ```rust
  pub trait CommandRunner  { fn run(&self, cmd: &str, ctx: &RunContext) -> ExitStatus; }
  pub trait FileSystem     { fn exists(&self, p: &Path) -> bool;
                             fn delete(&self, p: &Path) -> io::Result<()>;
                             fn read(&self, p: &Path) -> io::Result<String>;
                             fn create_dir_all(&self, p: &Path) -> io::Result<()>;
                             fn link_skill(&self, src: &Path, dst: &Path) -> io::Result<()>; }
  pub trait Worktrees      { fn create(&self, from: &str, token: &RunToken) -> Result<Worktree, _>;
                             fn teardown(&self, wt: Worktree); }     // never throws
  pub enum  WaitOutcome    { Elapsed, Interrupted }
  pub trait Clock          { fn now(&self) -> Instant;
                             fn wait(&self, d: Duration, stop: &StopToken) -> WaitOutcome; }
  pub trait SignalSource   { fn next_interrupt(&self) -> Interrupt; }   // blocks until SIGINT
  pub trait ProcessGroups  { fn kill_all(&self); }                     // forced-shutdown hook
  pub trait WorkflowRunner { fn run_once(&self, base: &RunContext) -> Signal; } // interpreter entry
  ```
  (`Worker` is reused from `afkd-worker`, not redefined.)
- `trigger` — the **trigger seam** + the `IntervalTrigger` impl (decision 6).
- `supervisor` — spawns service loops, owns the **shutdown state machine**
  (decision 4), joins on drain.

The engine is the deterministic core: with mock ports + `MockWorker` + a fake
`Clock` + a scripted `SignalSource`, the interpreter and supervisor are fully
unit-testable with no processes, no network, no sleeps.

### `afkd-host` (new) — the effectful adapters

Every real-world touch lives here; it is the only crate that pulls `nix`,
`signal-hook`, `std::process`, and git:

- `claude_worker` — the real `Worker`: maps `AgentSpec` → `claude` flags
  (decision 3), spawns without a shell in its own process group, merges env,
  races the deadline, parses the JSON envelope → `RunOutcome`.
- `command` — `CommandRunner` via the shell, in a process group.
- `fs` — `FileSystem`.
- `worktree` — `Worktrees` via `git worktree`.
- `registry` — the **process-group registry** (decision 7), implementing
  `ProcessGroups`; shared (`Arc`) by the worker, command runner, worktree adapter
  (registration) and the supervisor (forced `kill_all`).
- `signals` — `SignalSource` via `signal-hook` (SIGINT).
- `clock` — `Clock` via `recv_timeout` on the stop channel.

### `afkd-app` (extended) — wiring/façade

Stays the binary's single point of contact. Constructs the host adapters + the
shared registry, builds the supervisor from the loaded `Config`'s services, and
exposes `run(config) -> Outcome` that blocks until shutdown. Keeps the existing
`load` / `service_plan` / `plan_run` / `Outcome`. No engine *logic* moves here —
app only **wires**.

### `afkd` (bin) — unchanged thin shell

The `run` command calls `app::run`; everything else (arg parsing, rendering, exit
codes) is as ADR-0001/0003.

## Decision 3 — The real worker: `AgentSpec` → `claude` invocation

For a `run_agent` step the interpreter resolves the prompt (sugar expansion;
file-prompt read → empty on failure), looks up the agent (unknown → **fault**),
and hands a task to the `Worker`. The host worker then:

1. **Maps settings** to the verified flags: `--model`, `--effort`,
   `--permission-mode`, one `--add-dir` per granted dir (skills + the per-run
   scratch dir, which lives outside the working tree), plus `-p` and
   `--output-format json`. Model / effort / permission must map to values the CLI
   accepts; an unmappable value is **logged loudly and reported as `NoReply`**
   (→ the step faults), per spec. `max_turns` → see Open Question 1.
2. **Spawns** `claude` as a child **without a shell**, in the run's working
   directory (the worktree dir when inside an isolated copy, else the service
   root), in its **own process group** (`setpgid`), registered in the registry.
   The **prompt is the final positional arg, passed verbatim** (no shell ⇒ no
   escaping).
3. **Env** = this process's env with the run's `extra_env` merged on top (added
   values win) — carrying credentials and the scratch-dir location the bundled
   skills read.
4. **Classifies the single JSON envelope** → `RunOutcome` (below).

### Result classification

| `claude` JSON envelope                              | `RunOutcome`  | Step signal |
|----------------------------------------------------|---------------|-------------|
| `subtype = success` (`is_error = false`)           | `Finished`    | Proceed     |
| turn-limit subtype (e.g. `error_max_turns`)        | `Unfinished`  | Fault       |
| undecodable / absent / unmappable settings         | `NoReply`     | Fault       |
| deadline fired (process group killed) — not the JSON| `CutShort`    | Fault       |

The parser keys defensively off `is_error` + `subtype` prefix; the exact turn-limit
subtype string is confirmed by a live run (Open Question 2). `Finished` is **not**
itself proof of task success — a later gate step (e.g. `file_exists`) is the real
success signal; the agent step only confirms the run completed under its own power.

## Decision 4 — Shutdown state machine (SIGINT first=graceful, second=forced)

A pure state machine in `engine::supervisor`, driven by the `SignalSource`:

```
Running ──1st interrupt──▶ Graceful ──2nd interrupt──▶ Forced
```

- **Running.** Service loops run; the supervisor blocks on `SignalSource`.
- **Graceful (1st SIGINT).** Tell the user (stderr) it will stop after current
  work and that a second interrupt forces quit. Broadcast **stop** to every
  service loop (close/flip each `StopToken`, which wakes any `Clock::wait`
  immediately). **Start no new work**; **drain** in-flight work to completion by
  joining the loop threads. The graceful path does **not** kill children — it lets
  them finish or hit their own deadlines (per spec).
- **Forced (2nd SIGINT, arriving during the drain).** Call
  `ProcessGroups::kill_all()` — `killpg(SIGKILL)` on every tracked group so no
  child outlives the parent — then `process::exit(130)`. A forced exit leaves no
  detached child behind.

The machine is unit-tested by feeding a scripted `SignalSource`: one interrupt ⇒
assert graceful drain (loops joined, `kill_all` *not* called); two ⇒ assert
`kill_all` called then exit-130 intent.

## Decision 5 — Step interpreter

A workflow is an ordered `Vec<Step>`; the interpreter threads `RunContext` and runs
front-to-back, the **first `Break`/`Fault` ending the sequence** (else `Proceed`).
All kinds from the model (ADR-0001/0004):

- `RunAgent` — decision 3; non-`Finished` ⇒ fault ("agent did not finish").
- `RunWorkflow` — look up named workflow (missing ⇒ fault); run its steps in the
  **same** context; its signal becomes this step's signal.
- `RunCmd` — `CommandRunner` (shell, sugar expanded, `extra_env` added); exit 0 ⇒
  Proceed, non-zero / signal-killed ⇒ Fault naming the command.
- `FileExists` — resolve (sugar, then anchor to working dir if relative); present ⇒
  Proceed, absent ⇒ Fault ("not found"). As a conditional guard the fault reads as
  *false*, not failure.
- `DeleteFile` — best-effort; **always Proceed** even if absent.
- `Break` — yields `Break`; ends the sequence and stops an enclosing `Repeat`.
- `Worktree { from, body }` — `Worktrees::create` off `from` on a per-run branch
  named from the run token (an existing same-named branch is reset, not collided);
  create failure ⇒ Fault. Run `body` with `working_dir` switched to the copy (the
  scratch sugar still points outside it). **Teardown always runs** (remove copy +
  delete branch), never throws, never masks the body's outcome; the **body's
  signal is returned**.
- `If { cmd, body }` — evaluate the guard; Proceed ⇒ run body and return its
  signal; guard Fault/Break ⇒ treat as *false* ⇒ skip body and **Proceed** (a
  false condition is silent, not a failure).
- `Repeat { times, body }` — run body up to `times`; a `Break` stops the loop and
  continues past it; a `Fault` stops and **propagates outward**. A gate after the
  loop typically decides overall success.

Fault propagation summary (per spec): a fault aborts its sequence and travels
outward, except a conditional swallows a guard fault, and a worktree always cleans
up before passing its body's outcome along. Top-level: the interval trigger logs a
warning on a top-level fault; the card-board trigger (next slice) records a failed
attempt and may retry.

## Decision 6 — Trigger seam (Interval now, Trello next slice)

One seam the supervisor drives; the trigger owns *when* to fire, the supervisor
owns lifecycle and shutdown:

```rust
pub trait Trigger {
    /// Drive this service's loop until `stop` is signalled, then return once drained.
    fn drive(&self, runner: &dyn WorkflowRunner, clock: &dyn Clock, stop: &StopToken);
}
```

The seam hands the trigger exactly what both kinds need — a `WorkflowRunner`
(builds a fresh `RunContext` and interprets the service's steps once), a `Clock`
(interruptible waits), a `StopToken` — and nothing more.

- **`IntervalTrigger` (this slice).** `loop { match clock.wait(interval, stop) {
  Interrupted => return, Elapsed => runner.run_once(fresh_ctx) } }`. The interval
  is the **gap between** runs; a run never overlaps itself (serialized); a stop
  during the wait ends the loop with no further cycle. Default interval 1s.
- **`TrelloTrigger` (next slice).** Slots behind the same seam: `loop {
  clock.wait(poll, stop); poll board; if capacity, spawn run_once on a tracked
  background thread }`. Its internals (board client, comment-based claim lock,
  resume, attempts, lifecycle actions, in-flight set) are private to the impl — the
  seam needs none of them. Designing those internals is explicitly **out of scope**
  here; only the seam is fixed now. Its concurrency (poll keeps running
  while launched units proceed) is why `drive` owns its own loop rather than the
  supervisor calling a single `fire()`.

The supervisor spawns one thread per service running `trigger.drive(...)`, holds
each service's `StopToken`, and on graceful shutdown flips them and joins.

## Decision 7 — Process-group registry & the deadline race

**Registry.** One supervisor-owned `Arc<Registry>` shared by every effectful
adapter. On each spawn the adapter `setpgid`s the child into its own group and
registers `(run_token, pgid)`; on reap it deregisters. The registry offers:

- `kill_group(token)` — the **escalation**: `SIGINT`, `SIGINT`, `SIGTERM`,
  `SIGKILL` via `killpg`, ~1s grace after each, stopping as soon as the group is
  gone. Used by the deadline path.
- `kill_all()` — `killpg(SIGKILL)` on every tracked group; used by forced shutdown.

This is the single mechanism behind both "deadline cut-short" and "forced shutdown
kills all trees", so a forced exit leaves no orphaned children.

**Deadline race (per agent).** The host worker, after spawning, runs a reaper
thread that `wait()`s the child and sends on a `done` channel; the calling thread
does `recv_timeout(agent.timeout)` (default 1h):

- child settles first ⇒ drop the timer, classify the JSON envelope.
- deadline fires first ⇒ `registry.kill_group(token)` (the escalation above), log a
  warning, return `CutShort` ⇒ the step faults.

The *timing* is host-internal; the *policy* the interpreter sees is just
`RunOutcome::CutShort` ⇒ fault — so the interpreter tests the cut-short branch via
a scripted `MockWorker`, with no real clock.

## Decision 8 — SoC: concern → module → arrows

| Concern                                   | Home                                  | Depends on (ports/crates)                |
|-------------------------------------------|---------------------------------------|------------------------------------------|
| value types (config)                      | `afkd-config`                       | — (DAG root)                             |
| worker trait + task + `RunOutcome` + mock | `afkd-worker`                       | config                                   |
| step interpreter (pure control flow)      | `afkd-engine::interp`               | Worker, CommandRunner, FileSystem, Worktrees |
| run context + sugar/prompt resolution     | `afkd-engine::context`              | FileSystem                               |
| port (seam) definitions                   | `afkd-engine::ports`                | config types only                        |
| trigger seam + IntervalTrigger            | `afkd-engine::trigger`              | WorkflowRunner, Clock                    |
| supervisor + shutdown state machine       | `afkd-engine::supervisor`           | Trigger, SignalSource, ProcessGroups     |
| real `claude` worker (spawn/parse/deadline)| `afkd-host::claude_worker`         | engine ports, registry, config           |
| real command/fs/worktree/clock/signals    | `afkd-host::{command,fs,worktree,clock,signals}` | engine ports               |
| process-group registry + escalation       | `afkd-host::registry`               | nix                                      |
| wiring (build adapters, build supervisor) | `afkd-app`                          | host + engine                            |
| thin shell (args, render, exit codes)     | `afkd` (bin)                        | app                                      |

Dependency arrows: `config ◀ worker ◀ engine ◀ host ◀ app ◀ bin`. Pure
control-flow (engine) physically cannot reach effectful code (host) — the arrow
points the other way. Config never learns about the runtime.

## Decision 9 — Testability

- **Interpreter**: drive each step kind with mock `FileSystem` / `CommandRunner` /
  `Worktrees` and a `MockWorker` scripting each `RunOutcome` (incl. `CutShort`).
  Asserts: sequencing, break/fault propagation, conditional swallowing, worktree
  teardown-always, repeat bounds. No processes, no fs, no sleeps.
- **Supervisor / shutdown**: fake `Clock` (returns `Elapsed`/`Interrupted` on
  command, advances a logical instant) + scripted `SignalSource` + mock
  `ProcessGroups`. Asserts: interval gap semantics, no self-overlap, graceful drain
  joins without `kill_all`, second interrupt ⇒ `kill_all` then exit-130 intent.
- **Trigger**: `IntervalTrigger::drive` against a fake clock + a counting
  `WorkflowRunner`; assert run-once-per-elapse and immediate stop on interrupt.
- **Host adapters**: thin, integration-tested where cheap (real fs/tmp, a real
  short subprocess for the process-group/escalation path). **Live `claude` runs are
  checked by hand**, never in CI. The deterministic shell stays fully covered by
  the engine tests above.

## Open questions (recorded, not guessed)

1. **`--max-turns` is absent in `claude` 2.1.168** (verified via `--help`). The
   design assumes a max-turns flag. Candidates, none guessed into the design: pass
   `maxTurns` via `--settings '{...}'` **iff** that settings key is confirmed to
   exist; otherwise the limit is enforced only by the result subtype (`Unfinished`)
   plus afkd's own deadline. Must verify the settings key before implementing; do
   not invent a flag.
2. **Exact JSON `subtype` strings** for success vs turn-limit vs other errors —
   confirm by hand against real output; the parser keys defensively off
   `is_error` + `subtype` prefix until pinned.
3. **`If` guard generality.** The config model's `If { cmd }` only carries a
   command guard, but `file_exists` reads *as* a conditional guard. Confirm whether
   the conditional needs a general step-guard or the command guard suffices; the
   interpreter's "evaluate guard ⇒ Proceed=true" shape supports either if the model
   later widens.
4. **`--json-schema` vs `--output-format json`.** Classification uses the JSON
   envelope (decision 3). Whether to *also* pass `--json-schema` to constrain the
   agent's answer content is a product choice, not required for run classification.
5. **Crate names** `afkd-engine` / `afkd-host` are provisional (bikeshed:
   `engine`/`runtime`/`core`, `host`/`sys`/`adapters`). The *split* is the
   decision; the names are not.
6. **Registry scope.** One supervisor-owned registry (chosen) vs a
   process-global one. Supervisor-owned keeps lifetimes clear and still satisfies
   forced `kill_all`; revisit only if a use appears outside a supervisor.

## Consequences

- The sync `Worker` seam, `MockWorker`, and existing worker tests survive
  unchanged in shape — only the outcome type richens. ADR-0001's deferred
  sync-vs-async question is resolved **sync**.
- ADR-0001's placement of the real `ClaudeCliWorker` in `afkd-worker` is
  **superseded**: it moves to `afkd-host`, keeping the seam crate pure.
- Two new crates is more ceremony, but it buys the compile-enforced pure/effectful
  boundary the SoC priority calls for — the engine is unit-testable
  with zero real-world effects, mirroring how `afkd-config` is testable in
  isolation.
- The trigger seam admits the Trello trigger with no engine change; the registry
  leaves no orphaned children on a forced exit.
