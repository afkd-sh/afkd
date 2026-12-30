# ADR-0024 — Interactive TUI dashboard: the `afkd-tui` crate, the observer seam, and `run -i`

Status: accepted. 2026-06-25. Adds an interactive terminal dashboard for a live
`run`, attached with `afkd run -i` / `--interactive`. **The `run -i` spelling is
superseded by [ADR-0029](0029-implicit-run-default-command.md)** (now `afkd -i`);
the observer seam and TUI are untouched. **The Activity column (only) is
superseded by [ADR-0070](0070-next-column-supersedes-activity-sparkline.md)** (a
`Next` countdown replaces the sparkline); the rest of the dashboard stands.
**Amended (running once required `-i`) —
SUPERSEDED by [ADR-0058](0058-headless-run-and-daemon-hardening.md):** for one
interval the headless streaming run mode this ADR contrasts the dashboard against
was **removed** and a run without `-i` exited 2.
[ADR-0058](0058-headless-run-and-daemon-hardening.md) **restores headless** as the
default action (a bare `afkd`) alongside `afkd -i`, so the "headless `run`" the
Context/Decision reference is a front door again. The dashboard, observer seam, and
`-i` surface below are unchanged either way. The single engine concept
it introduces is an **observer seam** (a fire-and-forget `Reporter`); the dashboard
itself lives in a new backend-layer crate, `afkd-tui`, with a pure view-model
core and a thin crossterm shell.

**Builds on** [ADR-0005](0005-agentic-runtime.md) (the seam/supervisor split and
the `StepsRunner` per-fire seam), [ADR-0006](0006-provider-architecture.md) (the
one vendor-aware composition root the dashboard attaches in),
[ADR-0009](0009-parallel-and-sleep-steps.md) (the cooperative `StopToken` `q`
drives shutdown through), [ADR-0012](0012-service-lifecycle-hooks.md) (the
`init → arm → drive → cleanup` lifecycle the dashboard renders), and
[ADR-0018](0018-run-config-path.md) (the `run [PATH]` surface `-i` extends).

## Context

A headless `run` streams `[name]`-prefixed log lines — perfect for systemd/cron,
opaque for a human watching several services at once. There was no way to *see*, at
a glance, which services are armed, which are firing, their fire/ok/fail counts, the
step a fire is currently in, or recent fire activity.

The hard constraint was **one engine change only**: the pure engine
(`afkd-engine`) must not learn that a terminal, a renderer, or a vendor TUI crate
exists, and every existing engine test must keep compiling and passing unchanged.

## Decision

### The observer seam (the single engine concept)

A new **leaf** module `afkd_engine::report` defines a fire-and-forget observer:

- `trait Reporter: Send + Sync` with `&self`, `()`-returning methods —
  `service_armed`, `service_paused`, `fire_started`, `step_entered`, `fire_ok`,
  `fire_failed`. **OS-free and vendor-blind**: no TTY, no `std::process`, no render
  vocabulary. The **completion** events (`fire_ok`/`fire_failed`) carry an
  **engine-measured** `elapsed` as data — the authoritative fire duration the
  supervisor brackets with a plain wall-clock span (a deliberate revision of the
  original "no elapsed/duration field" rule, made to fix a short fire reading as 0
  activity). It is carried as a value, not a clock: no method exposes a time
  *source*, the seam stays OS-free/vendor-blind, and the front-end model stays a
  deterministic fold that reads no clock. Uptime and arrival-stamped timings remain
  front-end-owned, stamped with the front-end's own arrival instant.
- `struct NoopReporter` implementing every method as `{}` (the zero-cost default).
- `struct ReportHandle { Arc<dyn Reporter>, service }` carried in `RunContext`
  beside the `StopToken`. `report` is a leaf, so `context` may depend on it. Because
  `Arc<dyn Reporter>` is **not** `Debug` (the trait carries only `Send + Sync`),
  `ReportHandle` gets a **hand-written `Debug`** so `RunContext`'s derive still
  compiles.

The supervisor grows a private `reporter: Arc<dyn Reporter>` (default `NoopReporter`;
`Supervisor::new` unchanged) plus `with_reporter`. A `ReportingRunner` (a
`StepsRunner` decorator) wraps **every** service's runner unconditionally: it stamps
the service-bound `ReportHandle` onto the per-fire/per-body context and maps each
fire's `Signal` to `fire_ok`/`fire_failed`. The private `run_service_lifecycle`
emits `service_armed` directly, in the `init`-succeeded arm only — so a service whose
`init` faults **never** arms (its card stays dimmed/`DOWN`, never `ERR`). The
interpreter emits `step_entered` breadcrumbs on `run_agent`/`run_workflow`/
`in_worktree`/`in_sandbox`. With the no-op default every call is zero-cost and the
inner `Signal` is forwarded unchanged, so the decorator is transparent to the whole
existing suite.

**The system-layer threading edit.** `ServiceRunner::context_for` rebuilds a *fresh*
`RunContext` on the `PerRunSubdir` path (interval/daily/hourly/watch), copying only
chosen fields forward by hand. It must now also carry `ctx.report = base.report` —
exactly as it carries `ctx.stop` — or the stamped handle is reset to the no-op and
every breadcrumb is a silent no-op for the primary triggers. This is legitimate
threading, not a new concept; it is guarded by a `PerRunSubdir` integration test
that fails without the one line.

### The `afkd-tui` crate (own-crate isolation)

`afkd-tui → {afkd-engine, afkd-config, crossterm}`. Nothing in
engine/system/config/sandbox depends on it; only `afkd-app` does (the attach
wiring), so the one-way DAG arrow holds. The module split is strict:

- **Pure core** (`model`/`history`/`sparkline`/`layout`/`event`) — **zero** TTY
  dependency. Timestamps arrive as data, so the whole core is a deterministic fold
  (`DashboardModel::apply`) plus string/grid math, unit-tested without a terminal.
- **Effectful shell** (`shell`) — the lone crossterm user: raw mode behind an RAII
  guard that restores the terminal on drop *and* panic, redraw, and keypress →
  `Control`. It never `unwrap`/`expect`s; crossterm errors map to an `io::Result`.

The attached observer (`ChannelReporter`) transcribes each `Reporter` call to one
`ServiceEvent` on an `mpsc` channel; service threads only ever *send*, the shell's
tick loop on the main thread only ever *reads/folds* — no shared mutable model
crosses threads.

### The `run -i` surface

`afkd -i` / `--interactive` attaches the dashboard. **As amended (running requires
`-i`)** this is now the *only* run path: without `-i` the run is gated out with a
usage hint (exit 2), rather than falling back to a headless stream. The app's
`run_interactive` seeds the model from config, attaches the
observer via `with_reporter`, runs the supervisor on a background thread, and drives
the shell on the main thread. Two controls:

- **`q` (quit)** raises a first interrupt through the **same** `StopToken` path the
  supervisor already drains on (one shutdown mechanism, not two), via a composite
  interrupt inbox that also forwards a real SIGINT.
- **`r` (reload)** is **validate-then-drain-and-restart** at the app layer, needing
  no engine change: re-validate the config **offline** (the `validate` path); on a
  fault, show it **inline** and leave the running supervisor **untouched**; on
  success, drain the current supervisor (the existing graceful drain), rebuild from
  the new config, and run a fresh supervisor. The model/ring-buffers **outlive** the
  swap (history is preserved for surviving services).

### Deferrals

- **`[p] pause all` / `[s] restart svc`** render in the footer but are **inert/greyed
  `(soon)`**: both need a *supervisor control surface* that does not exist (pausing a
  live trigger loop; restarting one service thread) — a second engine change,
  forbidden here. Reserved for a future control seam.
- **Live per-thread hot-swap** of a reload (vs. drain-and-restart) is likewise
  deferred — it would need a supervisor reconfigure surface.
- **`afkd top`** is **reserved**, not spent here: a future attach-to-running-daemon
  read-only IPC observer.
