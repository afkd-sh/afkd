# ADR-0027 — Log-capture seam: a `LogSink` behind `pump_prefixed`

Status: accepted. 2026-06-25. Introduces a **new `LogSink` seam in the `engine`
crate** so a per-service **live log with scrollback** is possible in the interactive
TUI. Generalizes the `pump_prefixed` destination behind a `LogSink` trait; the default
`StdioSink` keeps headless output **byte-for-byte identical**, while the tui crate's
`ChannelLogSink` feeds a per-service ring buffer the log view reads.

> **Amended 2026-09-05** — the byte-for-byte claim in this paragraph, and in §Consequences
> below, no longer holds: `StdioSink` renders each line as printable cells. See
> [§Amendment (2026-09-05)](#amendment-2026-09-05--the-console-sink-sanitizes).

**Placement (accepted, supersedes the initial draft).** The `LogSink` trait + the
default `StdioSink` live in the **`engine`** crate, not `system`. The draft nominated
`system` (beside `pump_prefixed`), but the seam has **three** users — `system`'s
`pump_to_sink` (child stdout/stderr), the `engine` supervisor's init/cleanup-fault
diagnostics, and a worker/trigger drive-path diagnostic (the lazy file-watcher's
"cannot arm" line) — and the supervisor lives in the OS-free `engine`, which **cannot**
depend on `system` (the arrow points `engine ◀ system`). Defining the trait in `engine`
is the one placement that keeps the dependency arrows one-way for **all three** users:
`system`'s pump and `engine`'s supervisor both *use* it, and the front-end (`tui`/`app`)
*implements* it — exactly the ownership shape of the `Reporter` seam (trait in the
backend leaf, impl in the frontend). The seam itself stays OS-free and vendor-blind: it
names no TTY and no `std::process`; the default `StdioSink` is the only place real
console handles appear, and it is a `system`-free leaf so the engine stays pure.

**Builds on** [ADR-0024](0024-interactive-tui-dashboard.md) (the `ChannelReporter` /
`FireRing` pattern this mirrors, and the `run -i` wiring that attaches the sink) and the
existing `[name]`-prefixed line streaming. Pairs with
[ADR-0025](0025-tui-list-view.md) (the `l` key that opens the log) and
[ADR-0026](0026-service-control-seam.md) (the per-service control the log view sits
beside).

## Context

Today a child's stdout/stderr streams straight to the terminal: `pump_prefixed`
(`prefix.rs:75`) prepends the `[name]` prefix (already implemented, `prefix.rs:37`) and
writes each line to `stdout`/`stderr`; the streaming runner lives in `command.rs`, and
the child stdio is `SpawnStdio::PipedStreaming` (`subprocess.rs:51`). There is **no
per-service log buffer** — output is fire-and-forget to the console.

That is exactly wrong for the TUI. The interactive dashboard runs inside `ratatui`'s
**alternate screen**; any stray write to the real `stdout`/`stderr` corrupts the frame.
And to show a per-service log with scrollback (the `l` view of ADR-0025) we need the
lines **retained**, not flushed to a console that the TUI has taken over. Crucially this
also covers the **init/cleanup-fault `eprintln!` lines** (`supervisor.rs:339,363`) and
any worker diagnostics — in interactive mode those must not reach the terminal either.

## Decision

### Generalize the destination — a `LogSink` trait

Introduce a `LogSink` trait (in `engine`) that abstracts the `pump_prefixed`
destination. Where today `pump_prefixed` writes to a concrete `impl Write` console
handle, `system`'s sibling `pump_to_sink` writes to a `LogSink`:

- **`StdioSink`** (default) — writes prefixed bytes to the real `stdout`/`stderr`,
  **byte-for-byte** as today. `afkd run` (headless) uses this; `prefix.rs` and
  `command.rs` keep their current observable behavior, and `SpawnStdio::PipedStreaming`
  is unchanged. The default path is a pure rename of the destination type, not a
  behavior change.
- A sink for interactive mode (below) that **captures instead of prints**.

### The interactive sink and ring — siblings of the ADR-0024 pair

The **tui crate** provides a `ChannelLogSink` — the **sibling of `ChannelReporter`** —
that transcribes each prefixed line onto a channel rather than the console. Lines land
in a **per-service bounded ring buffer**, `LogRing` — the **sibling of `FireRing`** —
which the log view reads for its scrollback. The **app** wires the interactive sink in
`run -i`, exactly where it already attaches the observer via `with_reporter`.

### CRITICAL — nothing reaches the terminal in interactive mode

In interactive mode the sink **must not also write to the real `stdout`/`stderr`** — a
single stray byte corrupts the `ratatui` alternate screen. This is absolute and covers:

- child stdout/stderr (the `pump_prefixed` stream) — routed to the `ChannelLogSink`;
- the **init/cleanup-fault `eprintln!` lines** (`supervisor.rs:339,363`) — these must
  route **through the sink**, not the terminal;
- any worker diagnostics — likewise through the sink.

In **headless** mode `stdout`/`stderr` behavior is unchanged: the faults still
`eprintln!` to the console via the `StdioSink` path. The sink is the **single switch**
between "print to console" (headless) and "capture for the TUI" (interactive).

### SoC / DAG — the seam points backend-ward

The `LogSink` trait is defined in the **backend leaf `engine`** (the deepest crate that
uses it — the supervisor's fault diagnostics need the seam, and `engine ◀ system`, so it
cannot live in `system`) and **implemented by the frontend** (`tui`/`app`). `system`'s
`pump_to_sink` and `tui`'s `ChannelLogSink` consume it; the default `StdioSink` ships in
`engine` too. The DAG is **one-way**: the frontend depends on the backend, **never** the
reverse — `engine`/`system` must **not** depend on `tui`, exactly as they do not for the
`Reporter` seam. This mirrors ADR-0024's observer-seam ownership precisely: trait in the
backend leaf (`engine`), impl in the frontend crate, app does the wiring. The earlier
"beside `pump_prefixed` in `system`" sketch is superseded — `system` would have forced
`engine`'s supervisor to depend upward to reach the seam.

### Bounded and best-effort — never block a fire

- The ring is **bounded** and **drop-oldest** (scrollback is finite; old lines fall off
  the top).
- The channel is **best-effort**: on backpressure it **drops** rather than blocks — a
  full channel must **never stall a service fire**. Losing a log line under load is
  acceptable; pausing real work to log it is not.

### Log-view keys

| Key             | Action                  |
|-----------------|-------------------------|
| `i`/`j`, `↑`/`↓`| scroll                  |
| `g` / `G`       | top / bottom            |
| `f`             | follow (tail live)      |
| `l` / `esc`     | back to the list view   |

### Log-view target frame

A single service's live log with scrollback, 74-col aligned:

```
┌─ afkd › 1 deploy_stage ─────────────── ▶ busy · 02:21 · 128–139/139 ─┐
│ 12:01:58 [deploy_stage] trigger none: fire requested                 ░ │
│ 12:02:30 [deploy_stage] claimed task -> In Progress                  ░ │
│ 12:02:31 [deploy_stage] in_worktree .afkd/worktrees/deploy_stage-7 ░ │
│ 12:02:33 [deploy_stage] > workflow coder - step 1/4 read context     ░ │
│ 12:02:49 [deploy_stage]     agent explore: scanned 38 files          ░ │
│ 12:03:05 [deploy_stage] > workflow coder - step 2/4 implement        ░ │
│ 12:03:41 [deploy_stage]     edit src/deploy/plan.rs (+24 -6)         ░ │
│ 12:04:12 [deploy_stage] > workflow coder - step 3/4 verify           █ │
│ 12:04:40 [deploy_stage]     cargo test deploy:: ... 12 passed        █ │
│ 12:05:10 [deploy_stage] > workflow coder - step 4/4 commit           █ │
│ 12:05:22 [deploy_stage]     git commit c842ed0 feat(deploy): backoff █ │
│ 12:05:23 [deploy_stage]   running... (tailing live)                  █ │
├────────────────────────────────────────────────────────────────────────┤
│ [l]/[esc] back   i/j or ↑↓ scroll   g/G top/bot   f follow ●   q quit  │
└────────────────────────────────────────────────────────────────────────┘
```

## Consequences

- `pump_prefixed`/`command.rs` gain a destination type parameter; with the default
  `StdioSink` the headless output is unchanged, so the existing prefix/streaming tests
  stand (the `prefix.rs` pump test still asserts byte-for-byte output).
- The supervisor's fault `eprintln!`s are re-routed through the sink so they can be
  diverted in interactive mode; in headless mode they print as before.
- A new bounded `LogRing` and `ChannelLogSink` live in `afkd-tui`, mirroring the
  `FireRing`/`ChannelReporter` pair; the one-way DAG (`system` ⊀ `tui`) is preserved.
- Logs are lossy under backpressure by design — the scrollback can show a gap rather
  than ever stall a fire. Recorded so the gap is understood, not treated as a bug.

## Amendment (2026-09-05) — the console sink sanitizes

*The headline claim above is **reversed**.* The default `StdioSink` no longer keeps
headless output byte-for-byte: it renders each line as **printable cells** before the
single `write_all`.

**Why.** A log line is not always afkd's own text. A forge trigger narrates a work item's
title — `[trello] claimed card "<title>"` — and that title is whatever a stranger typed
into a public tracker; a child prints whatever it likes. The seam's original framing
treated the console as a faithful pipe, which made the shipped default (`--log-format`
unset) hand that stranger a write primitive on the operator's terminal: enough to clear
the screen, repaint over afkd's own output, set the window title, and — on terminals
honouring OSC 52 — write the system clipboard. The project's first security audit
measured it: `ESC=4  U+202E=2` on a daemon's own stdout for one hostile card
(`docs/security-review.md`, "Tracker text → agent and its tools").

The boundary is the **sink**, not the narration site, for the reason this ADR chose the
sink in the first place: it is the one chokepoint every producer already crosses, so no
vendor has to remember. The transform is `engine::logtext::sanitize_log_line` — the
function the tui's `ChannelLogSink` already ran, **moved down** to `engine` so the console
and the ring run the *same* code rather than two copies that drift.

**What changed.**

- On the console (`--log-format console`, the default): ANSI CSI/SGR sequences are dropped
  whole, a lone `ESC` is dropped, `\t` becomes one space, every other C0 control and `DEL`
  is dropped, and the Unicode format characters (`General_Category=Cf` — bidi overrides,
  the zero-width characters and joiner, the BOM, the tag block) are dropped. Non-UTF-8
  child bytes decode to `U+FFFD`.
- The same widening reaches the TUI ring and the served backfill for free: `Cf` was
  falling through the old sanitizer's `Cc`-only catch-all, so a title could *display* as
  text that reads differently from what it is.
- In the JSON record (`--log-format json`, and `daemon.log`): `DEL` and `Cf` are now
  **escaped**, not dropped — a machine stream's contract is losslessness plus validity.
  Astral `Cf` codepoints are emitted as surrogate pairs, since JSON has no six-digit
  escape. The escape set is chosen so that sanitizing a JSON record is a provable no-op,
  which is what keeps the JSON console stream byte-identical to what it emitted before.

**What did not change.**

- **Line framing.** One `write_all` per `write_line`, every `\n` where it was, an empty
  write still a zero-byte write. A line stays atomic against concurrent service threads.
- **Best-effort, no-panic.** The transform is total and infallible; a write error is still
  ignored, and the seam still never faults a fire.
- **The forensic copies.** `run.log` and `trace.jsonl` keep the raw bytes — a transcript
  is a record, not a render surface. Under `--log-format console` the `daemon.log` tee's
  two branches therefore diverge for a control-carrying message: the file keeps the raw
  bytes, the journal branch is sanitized. That is the right way round, and under the
  `--log-format json` that `packaging/afkd.service` ships they stay identical.

**Costs, accepted.** Child-process colour is lost on the console (nil under a daemon — the
child firehose goes to `run.log` only, ADR-0059 — and the TUI already stripped it); tabs
in child output stop aligning columns; `U+200D` ZWJ is dropped with the rest of `Cf`, so a
ZWJ emoji sequence degrades to its component glyphs. Each is the price of *one* transform,
which is what makes the console↔ring byte-identity provable (`app::parity` criterion 16).

## Relates / builds on

- **[ADR-0024](0024-interactive-tui-dashboard.md)** — `ChannelLogSink`/`LogRing` mirror
  its `ChannelReporter`/`FireRing`; the app wires the sink where it wires the observer.
- **[ADR-0025](0025-tui-list-view.md)** — the `l` key opens this log view; the back key
  returns to its list.
- **[ADR-0026](0026-service-control-seam.md)** — the log view sits beside the
  per-service start/stop control; a stopped service's scrollback survives in its ring.
