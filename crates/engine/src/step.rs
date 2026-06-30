//! The step-runner seam: the interpreter entry a trigger fires once per cycle,
//! plus the arbitrary-body entry the supervisor brackets a drive with.
//!
//! A [`StepsRunner`] runs one pass of a service's `on_trigger` body — not a named
//! `workflow NAME { }`. [`StepsRunner::run_once`] is what a
//! [`crate::trigger::Trigger`] fires each cycle; an implementation builds a fresh
//! per-run context and interprets the service's `on_trigger` steps, returning the
//! run's top-level [`Signal`].
//!
//! [`StepsRunner::run_body`] runs an **arbitrary** step body once through the same
//! interpreter and the same per-run context construction (working dir, scratch,
//! run token, **and the same `in_sandbox` policy registry**, ADR-0015 §2). It is
//! what the supervisor uses to run a service's `init` and `cleanup` bodies around
//! `trigger.drive(...)` (ADR-0012 §4): the lifecycle wrap is the engine's
//! bracket, run through the *same* runner that fires `on_trigger`, so no trigger
//! provider learns anything and the `Trigger`/drive seam is unchanged. `run_once`
//! is then just `run_body` over the service's stored `on_trigger` body. The base
//! context is unsandboxed (ADR-0015 §3): a policy is applied only by an
//! `in_sandbox` scope inside a body, never by a per-service seed.

use afkd_config::Step;

use crate::context::RunContext;
use crate::signal::Signal;

/// The interpreter entry a [`crate::trigger::Trigger`] fires once per cycle (the
/// service's `on_trigger` body), plus the [`run_body`](StepsRunner::run_body)
/// entry the supervisor uses to run a service's `init`/`cleanup` bodies once each
/// around the drive loop.
///
/// An implementation builds a fresh per-run context from `base` and interprets
/// the requested steps, returning the run's top-level [`Signal`]. The two entries
/// build that context identically and resolve `in_sandbox` scopes against the same
/// policy registry, so an `init`/`cleanup` spawn is confined exactly as an
/// `on_trigger` spawn is (ADR-0015 §2).
pub trait StepsRunner {
    /// Run the service's `on_trigger` body once against a context derived from
    /// `base`. This is the per-fire entry a trigger calls each cycle.
    fn run_once(&self, base: &RunContext) -> Signal;

    /// Run an arbitrary step `body` (an `init` or `cleanup` block, ADR-0012 §4)
    /// once against a context derived from `base` exactly as
    /// [`run_once`](StepsRunner::run_once) derives it — same working dir, scratch
    /// policy, run-token minting, and **`in_sandbox` policy registry** (ADR-0015
    /// §2). This is the seam the supervisor's lifecycle bracket runs
    /// `init`/`cleanup` through, so they reuse the interpreter wholesale without
    /// any trigger involvement.
    ///
    /// An **empty** body is an immediate [`Signal::Proceed`] — a service with no
    /// `init`/`cleanup` (the default) behaves exactly as before.
    fn run_body(&self, base: &RunContext, body: &[Step]) -> Signal;
}
