//! afkd agentic engine: the **pure control flow** of the runtime plus the
//! **concept seams** the effectful adapters implement (ADR-0005 decision 2,
//! ADR-0006 §8.1).
//!
//! This crate has no `std::process`, no real filesystem/git, and no signal
//! handling. Everything that touches the outside world is a trait defined in a
//! concept-named seam module ([`command`], [`filesystem`], [`worktree`],
//! [`clock`], [`interrupt`], [`process`], [`step`]); everything timing-related
//! goes through a [`clock::Clock`] the tests fake. The dependency arrow points
//! *into* this crate, so effectful code physically cannot leak back in — the
//! interpreter, triggers, and supervisor are unit-testable with mock seams, a
//! [`worker::MockWorker`], a fake clock, and a scripted signal source,
//! with zero real-world effects.
//!
//! Modules form a one-way internal DAG, leaves first:
//! - [`signal`] — the [`signal::Signal`] control-flow result vocabulary (leaf).
//! - [`sync`] — the concrete synchronization primitives (leaf): the
//!   [`sync::StopToken`] cooperative stop flag, the poison-recovering
//!   [`sync::lock`]/[`sync::read_lock`]/[`sync::write_lock`] guard helpers every
//!   crate above takes its guards through, and the [`sync::STOP_POLL`] period a
//!   stop-flag loop parks at.
//! - [`secret`] — the constant-time [`secret::ct_eq`] compare (leaf): the one
//!   implementation both authentication paths present a caller-supplied secret
//!   through (the control wire's TCP password, the webhook capability id).
//! - [`recover`] — the [`recover::RecoveryScope`] thread-local marker (leaf): a
//!   self-recovering thread (a trigger catching its own unit panic to keep
//!   polling) marks its `catch_unwind` window so a process-global panic hook
//!   stands down rather than tearing down a shared terminal mid-session.
//! - [`report`] — the [`report::Reporter`] observer seam and the
//!   [`report::ReportHandle`] carried in the context (leaf, ADR-0024): a
//!   fire-and-forget, OS-free, vendor-blind seam an attached front-end implements,
//!   defaulting to a zero-cost [`report::NoopReporter`].
//! - [`log`] — the [`log::LogSink`] log-capture seam (leaf, ADR-0027): generalises
//!   *where* a service's prefixed output lines go. The default [`log::StdioSink`]
//!   writes the assembled line to the headless console, rendered as printable cells
//!   ([`logtext`]); an interactive front-end's capturing sink routes lines off the
//!   terminal into a scrollback buffer. Defined here (not `system`) so the
//!   supervisor's fault diagnostics can route through it too while the crate stays
//!   OS-free.
//! - [`logtext`] — log-text hygiene (leaf): the one
//!   [`logtext::sanitize_log_line`] transform every surface that *renders* a captured
//!   line runs over it, so attacker-influenced text (a tracker title, a dependency's
//!   output) can never carry an escape sequence or a bidi override to the reader's
//!   terminal. Applied by [`log::StdioSink`] on the console side and by the
//!   front-end's capturing/backfill sinks on the ring side, so the two cannot drift.
//! - [`trace`] — the [`trace::TraceSink`] run-trace seam (leaf, ADR-0068): a third
//!   sibling of [`report`] and [`log`] carrying [`trace::TraceEvent`] open/close node
//!   events so an attached front-end can rebuild a run's tree. Vendor-blind and
//!   serializer-free; defaults to a zero-cost [`trace::NoopTraceSink`].
//! - [`run_id`] — the run-id grammar (leaf, ADR-0050 §5): the single builder
//!   both run-minting seam families call so keyless, manual, and unit-driven names
//!   never drift. Pure over a [`logclock::StampTime`] + an `exists` predicate.
//! - [`control`] — the [`control::ServiceControl`] command seam and the
//!   [`control::ControlHandle`] carried in the context (ADR-0026, ADR-0052 §5): the
//!   write-side mirror of [`report`], defaulting to a detached
//!   [`control::ControlHandle::noop`]. Not a leaf only because its reload commands
//!   carry a [`supervisor::SupervisedService`] recipe by pointer; it names no OS or
//!   vendor concept and calls nothing.
//! - [`action`] — the [`action::PluginActions`] seam a trigger hook's plugin actions and
//!   values go through, and the [`action::ActionHandle`] carried in the context (leaf,
//!   lang-v2 §13.8), defaulting to a handle that refuses every call; plus the
//!   [`action::PostRun`] facts a post-run hook reads.
//! - [`payload`] — the [`payload::Payload`] a trigger passes its run slots after the run
//!   (lang-v2 §12.6): an `fswatch`'s changes, a `webhook`'s request, a tracker's item.
//! - [`context`] — the [`context::RunContext`] threaded through a run, plus
//!   literal path resolution (leaf; carries a [`report::ReportHandle`] out and a
//!   [`control::ControlHandle`] in — both opaque, both defaulting to no-ops).
//! - [`sandbox`] — the confinement **carriage** seam (ADR-0011 §6/§7): the opaque
//!   [`sandbox::SandboxStack`] of [`sandbox::SandboxPolicy`] attachments carried
//!   to the spawn chokepoint but never interpreted here, plus the OS-free
//!   confinement *data* ([`sandbox::SpawnDirs`], [`sandbox::LaunchPlan`],
//!   [`sandbox::ConfinementError`]). The composition meet and the `Confiner` port
//!   live in the key-aware `afkd-sandbox` crate; `system` composes the stack at
//!   the chokepoint and a backend applies the result.
//! - the concept seams the adapters implement (sit above the leaves):
//!   [`command`], [`filesystem`], [`worktree`], [`clock`], [`interrupt`],
//!   [`process`], the per-run [`step::StepsRunner`], and the [`worker`] seam
//!   ([`worker::Worker`] + [`worker::MockWorker`], folded in from the former
//!   `afkd-worker` crate per ADR-0006 §8.1).
//! - [`skills`] — the pure skill-preparation step (ADR-0017 §5/§6, Revision §2):
//!   resolve named skills against the search roots through the
//!   [`filesystem::FileSystem`] seam, stage each flat under the run's scratch plugin
//!   dir (never `.claude/`, ADR-0019), and grant the resolved dir reachable
//!   read-only. Vendor-blind and OS-free; unit-tested against a fake FS.
//! - [`interp`] — the step interpreter: the sequence runner, every step kind,
//!   and prompt reading (via the [`filesystem::FileSystem`] seam), wiring the
//!   skill-prep step at the `run_agent` chokepoint.
//! - `eval` — the v2 evaluator the interpreter hands a `Step::Code` to: locals,
//!   expressions, statements, proc calls, `$` lines and `sh(...)` results (lang-v2
//!   §5-§8, §14.1), over the same command, clock and trace seams.
//! - [`wallclock`] — the [`wallclock::WallClock`] **calendar** seam (ADR-0016 §5):
//!   the engine's only civil-time source, defined here and satisfied in `system`
//!   over an IANA database; the monotonic [`clock::Clock`] stays calendar-blind.
//! - [`schedule`] — the pure `daily`/`hourly`/`monthly` schedule arithmetic (ADR-0016
//!   §2/§5, ADR-0048): given the configured `at`/`days`/`between`/`day` and a
//!   [`wallclock::CivilTime`], the [`std::time::Duration`] to the next run instant,
//!   fakeable and unit-tested.
//! - [`run`] — the no-overlap single-slot [`run::RunSlot`] the `drive` loops use
//!   to coalesce a burst of runs into one follow-up run (ADR-0016 §4).
//! - [`queue`] — the named cross-service mutual-exclusion lane (`queue NAME`): the
//!   priority-ordered [`queue::QueueSlot`] of the lane's declared parallelism (1 by
//!   default), the [`queue::QueueRegistry`] sharing
//!   one slot per name, and the [`queue::QueuedRunner`] decorator running a service's
//!   `init`/runs/`cleanup` through it. Where [`run`] serializes one service against
//!   itself, this serializes several services against each other.
//! - [`fswatch`] — the [`fswatch::FsWatch`] **filesystem-watch** seam (ADR-0016 §6):
//!   the engine's only file-change source, defined here and satisfied in `system`
//!   over a vendor watch crate; yields OS-free [`fswatch::PathEvent`]s, faked in tests.
//! - [`watch`] — the [`watch::WatchTrigger`]: the pure glob/ignore/event
//!   [`watch::WatchFilter`] plus the trailing-debounce state machine over the
//!   [`fswatch::FsWatch`] source (ADR-0016 §3/§6).
//! - [`trigger`] — the [`trigger::Trigger`] seam and the [`trigger::IntervalTrigger`],
//!   [`trigger::DailyTrigger`], [`trigger::HourlyTrigger`], [`trigger::MonthlyTrigger`]
//!   (ADR-0048), and [`trigger::ManualTrigger`] (ADR-0028) implementations.
//! - [`quit`] — the order a graceful quit stops services in: the [`quit::RunTimes`]
//!   lookup, the run-time bands slowest first, and the detached keepers last
//!   (ADR-0026's 2026-10-07 amendment).
//! - [`supervisor`] — the service supervisor and the shutdown state machine.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod action;
pub mod active_runs;
pub mod claimjournal;
pub mod clock;
pub mod command;
pub mod context;
pub mod control;
pub mod duejournal;
mod eval;
pub mod filesystem;
pub mod fswatch;
pub mod inbox;
pub mod interp;
pub mod interrupt;
pub mod jitter;
pub mod log;
pub mod logclock;
pub mod logtext;
pub mod narrate;
pub mod payload;
pub mod process;
pub mod queue;
pub mod quit;
pub mod readiness;
pub mod recover;
pub mod report;
pub mod run;
pub mod run_id;
pub mod run_ref;
pub mod sandbox;
pub mod schedule;
pub mod secret;
pub mod signal;
pub mod skills;
pub mod step;
pub mod supervisor;
pub mod sync;
pub mod trace;
pub mod trigger;
pub mod wallclock;
pub mod watch;
pub mod webhook;
pub mod webhooksource;
pub mod worker;
pub mod worktree;

// The doubles are the engine's own test scaffolding *and* the workspace's shared
// double library: every crate downstream of a seam defined here used to hand-roll
// its own `StepsRunner`/`LogSink`/`Clock`/`Reporter`. Gating on `feature =
// "testutil"` as well as `cfg(test)` is what lets a consumer reach them from its
// `[dev-dependencies]` — the feature is never enabled by a normal build, so a
// release artifact still never compiles this module.
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;
