//! The step-runner seam: the interpreter entry a trigger runs once per cycle,
//! plus the arbitrary-body entry the supervisor brackets a drive with.
//!
//! A [`StepsRunner`] runs one pass of a service's `on_trigger` code slot — not a
//! proc. [`StepsRunner::run_once`] is what a [`crate::trigger::Trigger`] runs each
//! cycle; an implementation builds a fresh per-run context and runs the service's
//! `on_trigger` [`Body`], returning the run's top-level [`Signal`].
//!
//! [`StepsRunner::run_body`] runs an **arbitrary** body once through the same
//! interpreter and the same per-run context construction (working dir, scratch,
//! run token, **and the same sandbox policy registry**, ADR-0015 §2). It is
//! what the supervisor uses to run a service's `init` and `cleanup` bodies around
//! `trigger.drive(...)` (ADR-0012 §4): the lifecycle wrap is the engine's
//! bracket, run through the *same* runner that runs `on_trigger`, so no trigger
//! provider learns anything and the `Trigger`/drive seam is unchanged. `run_once`
//! is then just `run_body` over the service's stored `on_trigger` body. The base
//! context is unsandboxed (ADR-0015 §3): a policy is applied only by a body's own
//! service sandbox ([`Body::confined`]) or a `with sandbox(s)` scope inside its code.

use std::sync::Arc;
use std::time::Duration;

use afkd_lang::ir;

use crate::action::PostRun;
use crate::context::RunContext;
use crate::signal::Signal;

/// The already-computed facts a single run produced, surfaced to a vendor's
/// terminal lifecycle dispatch (`on_done`/`on_fail`) so a post-run action can be
/// handed what the run actually did (the prerequisite for the `@{run:…}` seam).
///
/// Every field is a value the engine **already** computes and today drops on the
/// floor: the run's terminal control-flow [`Signal`], the run's wall-clock span
/// (the one authoritative duration the [`crate::supervisor::ReportingRunner`]
/// brackets and hands `run_ok`/`run_failed`, ADR-0024), and the run's summed
/// agent usage — cost/turns/tokens, the same aggregation the interpreter's
/// `run_workflow …: finished (<dur>, $<cost>)` line reports. No new measurement is
/// taken here.
///
/// It names no vendor concept — only [`Signal`], [`Duration`], and scalars — so
/// the seam stays vendor-blind (ADR-0006): the engine hands it *out* and learns
/// nothing back about the comment/issue/card the vendor is grooming.
#[derive(Debug, Clone)]
pub struct RunFacts {
    /// The run's terminal control-flow signal — both the outcome and the
    /// clean/fail discriminator (via [`succeeded`](RunFacts::succeeded)).
    pub outcome: Signal,
    /// The run's wall-clock duration, stamped at the `ReportingRunner` bracket
    /// (the one authoritative span, ADR-0024); [`Duration::ZERO`] until stamped.
    pub duration: Duration,
    /// The summed agent cost in USD across the run's `run_agent` steps.
    pub cost: f64,
    /// The summed turn count across the run's agents — `Some` only when every
    /// contributing envelope confirmed it (the present-only merge rule).
    pub turns: Option<u32>,
    /// The summed token count across the run's agents, merged the same way.
    pub tokens: Option<u64>,
    /// The name of the run directory this run wrote under `.afkd/runs/<service>/`
    /// — the run's own identity (§5's `<yymmdd>-<hhmmss>[-<ms>]` plus its kind
    /// suffix), stamped by the `ServiceRunner` from the directory it actually used
    /// rather than recomputed; `None` until stamped.
    pub run_id: Option<String>,
}

impl RunFacts {
    /// Facts carrying only a terminal `outcome`: no duration ([`Duration::ZERO`]),
    /// zero cost, no confirmed turns/tokens. The interpreter builds this (folding
    /// its aggregated cost/turns/tokens on top) and the `ReportingRunner` stamps
    /// the duration later; the trait default wraps a bare `run_once` signal with it.
    pub fn of(outcome: Signal) -> Self {
        RunFacts {
            outcome,
            duration: Duration::ZERO,
            cost: 0.0,
            turns: None,
            tokens: None,
            run_id: None,
        }
    }

    /// The neutral "no run happened" value: a [`Signal::Proceed`] outcome with
    /// zeroed facts. Passed to the pre-run `on_claim` dispatch (no run has run at
    /// claim time) and by unit-test callers that dispatch actions directly.
    pub fn none() -> Self {
        RunFacts::of(Signal::Proceed)
    }

    /// Whether the run's outcome is a success ([`Signal::Proceed`]/[`Signal::Break`])
    /// rather than a fault — the exact clean/fail discriminator every vendor drive
    /// loop already derives from the terminal signal.
    pub fn succeeded(&self) -> bool {
        !matches!(self.outcome, Signal::Fault(_))
    }

    /// What a post-run hook's context carries of these facts for its `outcome`
    /// parameter (lang-v2 §12.6, §13.8), `ok` the hook's verdict. When not ok, the error
    /// is the run's fault, or `failed` for a run judged failed with none — a bare `fail`'s
    /// spelling.
    pub fn post_run(&self, ok: bool) -> PostRun {
        let error = match (&self.outcome, ok) {
            (_, true) => String::new(),
            (Signal::Fault(reason), false) => reason.clone(),
            (_, false) => "failed".to_string(),
        };
        PostRun {
            ok,
            duration: self.duration,
            error,
        }
    }

    /// Stamp the run's measured wall-clock span onto these facts (the
    /// `ReportingRunner` bracket, ADR-0024).
    pub(crate) fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }

    /// Stamp the name of the run directory this run used onto these facts (the
    /// `ServiceRunner` seam, which owns the dir it minted/was handed).
    pub fn with_run_id(mut self, name: impl Into<String>) -> Self {
        self.run_id = Some(name.into());
        self
    }
}

/// A body a runner runs: a code slot's code, or none for a slot not written, and the
/// sandbox its service confines it to (`sandbox NAME`, lang-v2 §12.1).
///
/// The sandbox is the body's, not its code's: the [`crate::eval::Interpreter`] runs
/// the code inside the sandbox's node and `[sbox]` pair, so a fault the code's record
/// does not name is recorded inside that node, before `[sbox] leave`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Body {
    code: Option<Arc<ir::Code>>,
    sandbox: Option<String>,
}

impl Body {
    /// The body of `code`, unconfined; `None` is the empty body.
    pub fn new(code: Option<Arc<ir::Code>>) -> Self {
        Self {
            code,
            sandbox: None,
        }
    }

    /// This body confined to the sandbox named `sandbox`, when it names one: the
    /// outermost scope its code runs in, so a `with sandbox(s)` inside still only
    /// narrows, by the meet.
    ///
    /// An empty body stays empty and unconfined. Confining nothing is not free: the
    /// interpreter would enter and leave a scope nothing spawns in, narrating an
    /// `[sbox]` pair into a `run.log` and opening a `sandbox` node into a
    /// `trace.jsonl` — a whole run dir recording nothing. Left empty, the `run_body`
    /// guard sees it as empty and mints no run at all.
    pub fn confined(mut self, sandbox: Option<&str>) -> Self {
        if self.code.is_some() {
            self.sandbox = sandbox.map(str::to_string);
        }
        self
    }

    /// Whether there is no code to run.
    pub fn is_empty(&self) -> bool {
        self.code.is_none()
    }

    /// The code to run, if any.
    pub fn code(&self) -> Option<&ir::Code> {
        self.code.as_deref()
    }

    /// The sandbox the code runs confined to, if any.
    pub fn sandbox(&self) -> Option<&str> {
        self.sandbox.as_deref()
    }
}

/// The interpreter entry a [`crate::trigger::Trigger`] runs once per cycle (the
/// service's `on_trigger` body), plus the [`run_body`](StepsRunner::run_body)
/// entry the supervisor uses to run a service's `init`/`cleanup` bodies once each
/// around the drive loop.
///
/// An implementation builds a fresh per-run context from `base` and runs the
/// requested body, returning the run's top-level [`Signal`]. The two entries
/// build that context identically and resolve sandboxes against the same
/// policy registry, so an `init`/`cleanup` spawn is confined exactly as an
/// `on_trigger` spawn is (ADR-0015 §2).
pub trait StepsRunner {
    /// Run the service's `on_trigger` body once against a context derived from
    /// `base`. This is the per-run entry a trigger calls each cycle.
    fn run_once(&self, base: &RunContext) -> Signal;

    /// Run the service's `on_trigger` body once as [`run_once`](StepsRunner::run_once)
    /// does, returning the [`RunFacts`] the run produced — its terminal outcome
    /// plus the already-computed aggregate (cost/turns/tokens, and, at the
    /// `ReportingRunner`, the stamped run duration) — rather than the bare
    /// [`Signal`]. The vendor drive loops call this so a run's facts reach the
    /// terminal lifecycle dispatch.
    ///
    /// The two production runners override it (the interpreter folds the aggregate;
    /// the `ReportingRunner` stamps the authoritative run span). The default wraps
    /// [`run_once`](StepsRunner::run_once)'s signal with zeroed facts
    /// ([`RunFacts::of`]), so a test double that only scripts a `Signal` — and
    /// every interval/webhook caller that only wants the signal — needs no change.
    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        RunFacts::of(self.run_once(base))
    }

    /// Run an arbitrary `body` (an `init` or `cleanup` slot, ADR-0012 §4)
    /// once against a context derived from `base` exactly as
    /// [`run_once`](StepsRunner::run_once) derives it — same working dir, scratch
    /// policy, run-token minting, and **sandbox policy registry** (ADR-0015
    /// §2). This is the seam the supervisor's lifecycle bracket runs
    /// `init`/`cleanup` through, so they reuse the interpreter wholesale without
    /// any trigger involvement.
    ///
    /// An **empty** body is an immediate [`Signal::Proceed`] — a service with no
    /// `init`/`cleanup` (the default) behaves exactly as before.
    fn run_body(&self, base: &RunContext, body: &Body) -> Signal;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_runs_error_is_the_fault_or_failed_and_empty_when_ok() {
        let fault = "daemon.afkd:9: command failed: cargo test — ✗ 日本 (exit status 1)";
        let faulted =
            RunFacts::of(Signal::Fault(fault.into())).with_duration(Duration::from_millis(90_500));
        let failed = faulted.post_run(false);
        assert_eq!(
            failed,
            PostRun {
                ok: false,
                duration: Duration::from_millis(90_500),
                error: fault.into(),
            }
        );
        // A run judged failed with no fault of its own (a classify verdict) reads as a
        // bare `fail` does.
        assert_eq!(RunFacts::none().post_run(false).error, "failed");
        // The verdict wins over the signal: a parked run whose attempt faulted is ok.
        let parked = faulted.post_run(true);
        assert!(parked.ok);
        assert_eq!(parked.error, "");
    }

    #[test]
    fn confining_an_empty_body_leaves_it_empty_and_a_body_with_code_names_its_sandbox() {
        let empty = Body::default().confined(Some("locked — 鍵"));
        assert!(empty.is_empty());
        assert_eq!(empty.sandbox(), None, "an empty slot mints no [sbox] pair");
        assert_eq!(empty, Body::default());

        let code = crate::testutil::shell_body("echo 'grooming — 整理 ✓'");
        let written = code.code().cloned();
        let confined = code.clone().confined(Some("locked — 鍵"));
        assert!(!confined.is_empty());
        assert_eq!(confined.sandbox(), Some("locked — 鍵"));
        assert_eq!(
            confined.code(),
            written.as_ref(),
            "confining keeps the code"
        );
        // No sandbox written leaves a body with code unconfined.
        assert_eq!(code.clone().confined(None), code);
    }
}
