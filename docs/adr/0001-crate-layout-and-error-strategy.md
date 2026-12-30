# ADR-0001 — Crate layout, binary/library split, worker seam, error strategy

Status: accepted (Phase 1 — first vertical slice)

## Context
afkd is an agent-orchestration CLI: it loads a configuration that declares
workflows, services, triggers, and agents, and (in its working mode) drives an
AI worker per service. This slice builds the **deterministic shell only** — the
command-line surface and configuration loading/validation. The agentic core is
out of scope except as a trait seam plus a mock.

We want the layering ripgrep demonstrates, applied to afkd's own behavior
(not its layout):
- A **thin binary over a real library**: ripgrep's `main() -> ExitCode` does
  almost nothing but call `run(flags::parse())`; every unit of real work lives
  in library crates (`grep`, `ignore`, `searcher`, …). The binary owns only
  process concerns (exit codes, broken-pipe handling, error rendering).
- **Small, focused crates in a one-way DAG**: ripgrep's crates form an acyclic
  dependency graph (`matcher` ← `searcher`/`printer` ← the `grep` umbrella ←
  `core`). No crate reaches back up.
- **Focused error types in libraries, `anyhow` at the binary top**: each library
  exposes its own typed error; the binary uses `anyhow` and downcasts when it
  needs to special-case a cause.

## Decision

### Workspace layout
A virtual (root) workspace manifest with three library crates and one thin
binary crate:

```
afkd/                      # virtual workspace manifest ([workspace] only)
  crates/
    config/   afkd-config  # DSL: model types, lexer, parser, includes, validation
    worker/   afkd-worker  # the model-client/worker trait seam + MockWorker
    app/      afkd-app     # orchestration: load+validate, service plan, run-mode engine
    cli/      afkd         # thin binary: arg parsing, dispatch, rendering, exit codes
```

Binary name: `afkd` (produced by `crates/cli`).

### Dependency direction (one-way, acyclic)
```
afkd (cli/bin)  ->  afkd-app  ->  afkd-worker  ->  afkd-config
                            \------------------------->  afkd-config
```
- `afkd-config` depends on no internal crate. It is the root of the DAG.
- `afkd-worker` depends only on `afkd-config` (it consumes the `AgentSpec`
  value type; it translates those plain values into a worker's vocabulary).
- `afkd-app` depends on `afkd-config` and `afkd-worker`.
- `afkd` (bin) depends only on `afkd-app` (and `anyhow`, `lexopt`,
  `termcolor` for the shell concerns). It never reaches past `app`.

No crate depends on a crate above it; there are no cycles.

### Crate responsibilities

**`afkd-config`** — pure, I/O-light, no model calls, no process concerns.
Two internal layers so downstream crates can depend on the value types without
the parser:
- `model` — plain value types with no parsing logic: `Config`, `Workflow`,
  `Step`, `Service`, `Trigger`, `AgentSpec`, `LifecycleAction`, etc. These carry
  *plain values* (e.g. an agent's `model`/`effort` are strings/enums the worker
  layer later interprets — per spec, the config does not interpret them).
- `parse` + `validate` — lexer, recursive-descent parser, include resolution
  with cycle detection, and the validation pass. Surfaces `ConfigError`.
- A `SourceLoader` trait abstracts reading a file's text by path so includes can
  be resolved against an in-memory map in tests and against the filesystem in
  production (`FsLoader`). This also localizes the "paths resolve relative to the
  referencing file" rule (ADR-0002): the loader is handed each file's own base
  directory.
- Construction of a loaded configuration uses a **builder**
  (`ConfigLoader::builder().loader(..).root(path).load()`), keeping the many
  optional knobs (loader, base dir, include depth limit) out of a wide
  constructor.

**`afkd-worker`** — the trait seam and nothing live in this slice.
```rust
/// What the orchestrator hands a worker for one unit of work.
pub struct WorkerTask { /* agent spec, prompt, working dir, … */ }
pub struct WorkerOutcome { /* success/failure, captured output … */ }

pub trait Worker {
    fn run(&self, task: &WorkerTask) -> Result<WorkerOutcome, WorkerError>;
}
```
- `MockWorker` (in this crate, behind `#[cfg(any(test, feature = "mock"))]` or a
  plain public type) returns scripted/replay outcomes for tests and for driving
  the deterministic shell without contacting a model.
- The real `ClaudeCliWorker` (a later slice) will shell out to the `claude` CLI,
  translating `AgentSpec` (model/effort/permission/max_turns/timeout/skills) into
  CLI flags. It is **named but not implemented here**.
- The trait is synchronous for this slice; making `run` async (or returning a
  handle the supervisor polls) is an open question deferred to the concurrency
  slice (see Open questions).

**`afkd-app`** — orchestration the binary drives, with no terminal styling.
- `load(path) -> Result<LoadedConfig, ConfigError>`: wraps `afkd-config`.
- A **service plan**: an iterator over services yielding the descriptive line
  the run mode prints (name, trigger kind, step count, working location) — an
  iterator-based API, not a pre-built `Vec`.
- The run-mode engine entry point: the refusal path (no service configured →
  failure) is implemented deterministically here; the concurrent supervisor that
  actually drives `Worker`s is **out of scope** for this slice and exists only as
  the seam above.
- Exposes a small `Outcome`/exit-intent enum the binary maps to process exit
  codes, so exit-code policy is testable without a process.

**`afkd` (cli/bin)** — the shell.
- `main() -> std::process::ExitCode` mirrors ripgrep: it calls a single `run`
  that returns `anyhow::Result<ExitCode>`, then renders any escaping error.
- Argument parsing with **`lexopt`** (see ADR-0003) for total control over the
  surface: which words are modes, which are unrecognized, and the exact exit
  code per case — clap's built-in help/version/error behavior fights the spec.
- Owns rendering: the structured `ConfigError` banner, the generic
  unexpected-error path, and the version/help/usage text.

### Error strategy
- **Libraries use `thiserror`.** `afkd-config` exposes `ConfigError`
  (variants for read failures, unbalanced/unexpected braces with line numbers,
  unknown definition/trigger/step kinds, missing trigger, duplicate top-level
  name, unreadable include, include cycle). `afkd-worker` exposes
  `WorkerError`. Each variant carries the data the binary needs to render a good
  message (line numbers, names, paths) — no pre-formatted strings baked into the
  error.
- **The binary uses `anyhow`.** `run` returns `anyhow::Result<ExitCode>`. The binary
  downcasts to `ConfigError` to render the structured, styled "Could not load
  configuration" banner with suggested fixes; anything else that escapes renders through
  the generic "unexpected error occurred" path with its cause chain. (Per ADR-0002 a
  *missing main config* goes through the structured path, not the generic stack-trace
  path.)
- **No `unwrap()`/`expect()` on fallible paths outside tests.** Enforced by
  `#![deny(clippy::unwrap_used, clippy::expect_used)]` at crate roots (allowed in
  `#[cfg(test)]`). Infallible invariants may use `expect` with a justifying
  message only where genuinely infallible.

### Quality gates (workspace-wide)
- `cargo clippy --all-targets -- -D warnings`.
- `cargo fmt --check` (a committed `rustfmt.toml`).
- `cargo doc --no-deps` clean (no broken intra-doc links); every public item
  documented; `#![warn(missing_docs)]` on library crates.

## Amendment (2026-10-19) — afkd-config folds into afkd-lang

Once the afk language (`docs/lang-design.md`) replaced the v1 parser, `afkd-config` parsed
nothing: it held the runtime model (`Config` and the types under it), the lowering of a
checked program onto that model, the load that drives the whole pipeline, the settings,
trigger and keymap readers, and the load and wiring findings. All of it now lives in `afkd-lang`, beside the
language whose output it is, and `afkd-config` is gone. `afkd-lang` is the root of the DAG
together with its proc-macro, `afkd-lang-derive` (formerly `afkd-config-derive`, which
derives `StripSpans` over the model). The core crates today are `lang`, `lang-derive`,
`engine` and `sandbox`.

The error strategy above holds, moved with the code: `ConfigError` remains the library's
`thiserror` error for load and wiring faults, and a language fault (a spanned `Diagnostic`)
travels in it already rendered, as `ConfigError::Lang`. The moved modules keep the
no-`unwrap`/`expect` rule outside tests, and `afkd-lang` carries `#![warn(missing_docs)]`.
The model and lowering build for WebAssembly with the rest of the language; only the
loader, which reads config files, is compiled out of the browser's checker.

The body above records the slice as it was decided and is left as written.

## Consequences
- The agentic core can be added behind `Worker` without touching `config` or the
  CLI surface — the seam is the only contract.
- `afkd-config` is reusable and testable in complete isolation (no process, no
  network, no model), exactly as ripgrep's `ignore`/`grep` crates are.
- Four crates is more ceremony than a single binary, but it buys the one-way
  dependency direction and the test isolation the principles call for; it is the
  smallest split that keeps the worker seam from leaking process concerns into
  config.

## Open questions
- **`Worker` sync vs async.** Deferred to the supervisor slice; the concurrent
  run mode may want `async` or a poll-based handle. Recorded, not guessed.
- Whether `afkd-app` should split into `app` (engine) and `cli-args` once the
  surface grows; for one slice it stays together.
