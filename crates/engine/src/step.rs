//! The step-runner seam: the interpreter entry a trigger runs once per cycle, plus the
//! arbitrary-body entry the supervisor runs `init` and `cleanup` through, so the
//! lifecycle bracket reuses the same runner and no trigger learns of it.

use std::sync::Arc;
use std::time::Duration;

use afkd_lang::ir;
use serde::{Deserialize, Serialize};

use crate::action::PostRun;
use crate::context::RunContext;
use crate::run::InFlightHold;
use crate::signal::Signal;

/// The facts a single run produced, handed to a post-run hook: its terminal [`Signal`],
/// its authoritative span, its summed agent usage and its run dir's name. All already
/// computed elsewhere; nothing is measured here.
#[derive(Debug, Clone)]
pub struct RunFacts {
    /// The run's terminal control-flow signal.
    pub outcome: Signal,
    /// The run's wall-clock duration, stamped at the `ReportingRunner` bracket;
    /// [`Duration::ZERO`] until stamped.
    pub duration: Duration,
    /// The summed agent cost in USD across the run's sends.
    pub cost: f64,
    /// The summed turn count, `Some` only when every contributing envelope confirmed it.
    pub turns: Option<u32>,
    /// The summed token count across the run's agents, merged the same way.
    pub tokens: Option<u64>,
    /// The name of the run directory this run wrote, stamped from the directory actually
    /// used rather than recomputed; `None` until stamped.
    pub run_id: Option<String>,
    /// The run's trigger parked its unit, so the run is reported and recorded as parked
    /// whatever its signal; `false` until the trigger's verdict is stamped.
    pub parked: bool,
    /// A stop cut the run's wait for a lane or a lock before that block ran, so the run
    /// ends stopped rather than failed (reference §17.6); `false` for any other end.
    pub stopped: bool,
}

/// How a run ended, as it is reported and recorded: the one word a trace's `ended` record,
/// `afkd status` and `afkd runs` give for it, one of `ok`, `failed`, `parked` and `stopped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunVerdict {
    /// The run ended without a fault.
    Ok,
    /// The run ended in a fault.
    Failed,
    /// The run's trigger parked its unit: not a fault, whatever the run's signal.
    Parked,
    /// A stop cut the run's wait for a lane or a lock before that block ran: not a fault.
    Stopped,
}

impl RunVerdict {
    /// The word the verdict is recorded and shown as.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Parked => "parked",
            Self::Stopped => "stopped",
        }
    }
}

impl RunFacts {
    /// Facts carrying only a terminal `outcome`, everything else zero or absent.
    #[must_use]
    pub fn of(outcome: Signal) -> Self {
        Self {
            outcome,
            duration: Duration::ZERO,
            cost: 0.0,
            turns: None,
            tokens: None,
            run_id: None,
            parked: false,
            stopped: false,
        }
    }

    /// The "no run happened" value, passed to the pre-run `on_claim` dispatch.
    #[must_use]
    pub fn none() -> Self {
        Self::of(Signal::Proceed)
    }

    /// Whether the run's outcome is a success rather than a fault.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        !matches!(self.outcome, Signal::Fault(_))
    }

    /// How the run ended: [`RunVerdict::Parked`] when its trigger parked it, else
    /// [`RunVerdict::Stopped`] when a stop cut its wait, else [`RunVerdict::Failed`] on a
    /// fault, else [`RunVerdict::Ok`].
    #[must_use]
    pub fn verdict(&self) -> RunVerdict {
        if self.parked {
            RunVerdict::Parked
        } else if self.stopped {
            RunVerdict::Stopped
        } else if self.succeeded() {
            RunVerdict::Ok
        } else {
            RunVerdict::Failed
        }
    }

    /// The facts a post-run hook's `outcome` parameter is made of, `ok` the hook's verdict.
    /// When not ok, the error is the run's fault, or `failed` when it has none.
    #[must_use]
    pub fn post_run(&self, ok: bool) -> PostRun {
        let error = match (&self.outcome, ok) {
            (_, true) => String::new(),
            (Signal::Fault(reason), false) => reason.clone(),
            (_, false) => "failed".to_owned(),
        };
        PostRun {
            ok,
            duration: self.duration,
            error,
        }
    }

    /// Stamps the run's measured wall-clock span onto these facts.
    pub(crate) fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }

    /// Stamps the name of the run directory this run used onto these facts.
    #[must_use]
    pub fn with_run_id(mut self, name: impl Into<String>) -> Self {
        self.run_id = Some(name.into());
        self
    }
}

/// A body a runner runs: a code slot's code, or none for a slot not written, and the
/// sandbox its service confines it to. The sandbox is the body's, so a fault the code's
/// record does not name is recorded inside the sandbox's node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Body {
    code: Option<Arc<ir::Code>>,
    sandbox: Option<String>,
}

impl Body {
    /// The body of `code`, unconfined; `None` is the empty body.
    #[must_use]
    pub fn new(code: Option<Arc<ir::Code>>) -> Self {
        Self {
            code,
            sandbox: None,
        }
    }

    /// This body confined to the sandbox named `sandbox`, the outermost scope its code runs
    /// in. An empty body stays unconfined: confining nothing would mint a whole run dir that
    /// records only a `Sandbox` node.
    #[must_use]
    pub fn confined(mut self, sandbox: Option<&str>) -> Self {
        if self.code.is_some() {
            self.sandbox = sandbox.map(str::to_owned);
        }
        self
    }

    /// Whether there is no code to run.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.code.is_none()
    }

    /// The code to run, if any.
    #[must_use]
    pub fn code(&self) -> Option<&ir::Code> {
        self.code.as_deref()
    }

    /// The sandbox the code runs confined to, if any.
    #[must_use]
    pub fn sandbox(&self) -> Option<&str> {
        self.sandbox.as_deref()
    }

    /// The line the run of this body is the root of in the trace: the code's name, `main` or
    /// the slot's key, and the unit the run claimed in parentheses when it claimed one,
    /// `on_run(fix-the-build)`. Empty for an empty body, which no run records.
    #[must_use]
    pub fn root(&self, claim: Option<&str>) -> String {
        let Some(code) = &self.code else {
            return String::new();
        };
        match claim {
            Some(claim) => format!("{}({claim})", code.name),
            None => code.name.clone(),
        }
    }
}

/// The interpreter entry a trigger runs once per cycle, plus the
/// [`run_body`](StepsRunner::run_body) entry for `init`/`cleanup`. Both build the per-run
/// context identically, so a lifecycle spawn is confined exactly as a run's is.
pub trait StepsRunner {
    /// Runs the service's `on_trigger` body once against a context derived from `base`.
    fn run_once(&self, base: &RunContext) -> Signal;

    /// [`run_once`](StepsRunner::run_once), returning the run's [`RunFacts`] rather than the
    /// bare signal, so a run's facts reach the post-run hooks. The default wraps the signal
    /// with zeroed facts, so a test double that scripts only a `Signal` needs nothing more.
    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        RunFacts::of(self.run_once(base))
    }

    /// [`run_once_facts`](StepsRunner::run_once_facts), with the trigger's verdict taken
    /// inside the run's bracket: `parks` is called once with the run's facts, and says
    /// whether the trigger parks the run's unit, so the run's end is reported and recorded
    /// as parked rather than failed. The default stamps `parked` after the run; a runner
    /// that records the run's end calls `parks` before it writes the record.
    fn run_once_settled(&self, base: &RunContext, parks: &dyn Fn(&RunFacts) -> bool) -> RunFacts {
        let mut facts = self.run_once_facts(base);
        facts.parked = parks(&facts);
        facts
    }

    /// Runs an arbitrary `body` once against a context derived from `base` exactly as
    /// `run_once` derives it; an empty body is an immediate [`Signal::Proceed`].
    fn run_body(&self, base: &RunContext, body: &Body) -> Signal;

    /// Runs a service's `on_fail` `body` once in the context `base`, the failed run's own
    /// kept directory and token ([`RunContext::after_fault`]). The default is
    /// [`run_body`](StepsRunner::run_body), which mints that directory afresh; a runner that
    /// owns a run directory runs the body where it is handed instead, opening no `run.log`
    /// or trace, since the run's own are closed. An empty body is an immediate
    /// [`Signal::Proceed`].
    fn run_hook(&self, base: &RunContext, body: &Body) -> Signal {
        self.run_body(base, body)
    }

    /// Holds the service's [`InFlight`](crate::run::InFlight) latch for work that is a run
    /// in flight before the run itself begins, as a claim-bearing beat is once it has the
    /// lane; `None` once a reload's restart has wound the arm, and the work must not start.
    /// The default tracks nothing, so a runner with no latch beneath it always admits.
    fn hold(&self) -> Option<InFlightHold> {
        Some(InFlightHold::untracked())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_runs_error_is_the_fault_or_failed_and_empty_when_ok() {
        let fault = "daemon.afk:9: command failed: cargo test — ✗ 日本 (exit status 1)";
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
    fn a_verdict_is_parked_over_stopped_over_a_fault_over_ok() {
        assert_eq!(RunFacts::of(Signal::Proceed).verdict(), RunVerdict::Ok);
        assert_eq!(RunFacts::of(Signal::Break).verdict(), RunVerdict::Ok);
        let fault = RunFacts::of(Signal::Fault("boom".into()));
        assert_eq!(fault.verdict(), RunVerdict::Failed);
        let mut parked = fault.clone();
        parked.parked = true;
        assert_eq!(parked.verdict(), RunVerdict::Parked);
        let mut clean = RunFacts::of(Signal::Proceed);
        clean.parked = true;
        assert_eq!(clean.verdict(), RunVerdict::Parked);
        let mut stopped = fault.clone();
        stopped.stopped = true;
        assert_eq!(stopped.verdict(), RunVerdict::Stopped);
        let mut both = stopped.clone();
        both.parked = true;
        assert_eq!(both.verdict(), RunVerdict::Parked);
        assert_eq!(
            [
                RunVerdict::Ok,
                RunVerdict::Failed,
                RunVerdict::Parked,
                RunVerdict::Stopped
            ]
            .map(RunVerdict::as_str),
            ["ok", "failed", "parked", "stopped"]
        );
    }

    #[test]
    fn a_bodys_root_is_its_codes_name_and_the_claim_it_runs_for() {
        let body = crate::testutil::shell_body("echo 'grooming — 整理 ✓'");
        assert_eq!(body.root(None), "main");
        assert_eq!(body.root(Some("ENG-2011")), "main(ENG-2011)");
        assert_eq!(body.root(Some("acme/widgets#7")), "main(acme/widgets#7)");
        assert_eq!(Body::default().root(Some("ENG-2011")), "");
    }

    #[test]
    fn confining_an_empty_body_leaves_it_empty_and_a_body_with_code_names_its_sandbox() {
        let empty = Body::default().confined(Some("locked — 鍵"));
        assert!(empty.is_empty());
        assert_eq!(empty.sandbox(), None, "an empty slot mints no sandbox node");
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
