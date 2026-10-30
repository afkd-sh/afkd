//! The `webhook` doorbell trigger (ADR-0055): the watch trigger without its debounce.
//! Each authenticated delivery is one run, passed its request as [`Payload::Request`],
//! and a delivery landing mid-run waits in the source for the next beat. A source that
//! cannot bind, or lost its endpoint, faults the service rather than leaving it looking
//! armed behind a doorbell nobody can ring.

use crate::clock::Clock;
use crate::context::RunContext;
use crate::payload::Payload;
use crate::run::RunGate;
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::trigger::{DriveOutcome, Trigger};
use crate::webhooksource::{DeliveryOutcome, WebhookRequest, WebhookSource};

/// Runs a service when an authenticated inbound request arrives: block on the source,
/// run once, re-block.
pub struct WebhookTrigger {
    source: Box<dyn WebhookSource + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`).
    gate: RunGate,
}

impl std::fmt::Debug for WebhookTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookTrigger")
            .field("base", &self.base)
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

impl WebhookTrigger {
    /// A webhook trigger over `source`, building each run from `base`.
    #[must_use]
    pub fn new(source: Box<dyn WebhookSource + Send + Sync>, base: RunContext) -> Self {
        Self {
            source,
            base,
            gate: RunGate::new(),
        }
    }

    /// The base context of a run passed `request`, under `stop`.
    fn run_context(&self, request: WebhookRequest, stop: &StopToken) -> RunContext {
        self.base
            .clone()
            .with_payload(Payload::Request(request))
            .with_stop(stop.clone())
    }
}

impl Trigger for WebhookTrigger {
    /// Runs the webhook loop until `stop` is flipped or the source loses its endpoint.
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        _clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // The supervisor's clock is unused: the doorbell runs on delivery, not on time.
        loop {
            if stop.is_stopped() {
                // A shutdown is not a run: drain a pending forced run.
                self.gate.take();
                return DriveOutcome::Drained;
            }
            // A forced run runs at the top of the beat, whatever the network does.
            if self.gate.take() {
                let _ = runner.run_once(&self.run_context(WebhookRequest::default(), stop));
                continue;
            }
            // Idle: block under the gate's wake child, so an operator run wakes it at once.
            let wake = self.gate.begin_wait(stop);
            let outcome = self.source.next_delivery(&wake);
            self.gate.end_wait();
            match outcome {
                DeliveryOutcome::Delivered(request) => {
                    let _ = runner.run_once(&self.run_context(request, stop));
                }
                DeliveryOutcome::Interrupted => {
                    // The wake child flipped without the real stop: a forced run, which the top of
                    // the loop takes.
                    let forced = wake.is_stopped() && !stop.is_stopped();
                    if !forced {
                        self.gate.take();
                        return DriveOutcome::Drained;
                    }
                }
                DeliveryOutcome::Failed(reason) => {
                    self.gate.take();
                    return DriveOutcome::Faulted(reason);
                }
            }
        }
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::testutil::{
        CountingRunner, DeliveryScript, FakeClock, FakeWebhookSource, ScriptRunner,
    };
    use std::sync::Arc;

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// Builds a webhook trigger over the scripted source.
    fn trigger_with(script: DeliveryScript) -> (WebhookTrigger, CountingRunner, StopToken) {
        let stop = StopToken::new();
        let source = Box::new(FakeWebhookSource::new(script, stop.clone()));
        let trigger = WebhookTrigger::new(source, base());
        (trigger, CountingRunner::new(), stop)
    }

    #[test]
    fn deliveries_during_a_run_coalesce_to_one_follow_up() {
        // Single-slot no-overlap (§4): a first delivery runs once; while that run is
        // "in flight" the adapter buffers a second delivery, which the next read drains
        // into exactly ONE follow-up run. The last run is never dropped.
        let script = DeliveryScript::new().delivered().delivered().interrupted();
        let (trigger, runner, stop) = trigger_with(script);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(
            runner.runs(),
            2,
            "a delivery during a run produces exactly one follow-up; none dropped"
        );
    }

    /// An operator `[t]` forced run on an idle webhook service runs once, whatever the
    /// network does, then the exhausted source drains the loop. Leg 1: a run pending
    /// before the loop parks is taken at the top of the first beat, before any source
    /// read, unless a real stop drains it first. Leg 2: a run arriving while the webhook is BLOCKED
    /// on an idle source read wakes it immediately (the gate flips the wait's child).
    #[test]
    fn a_forced_run_runs_once() {
        let (trigger, runner, stop) = trigger_with(DeliveryScript::new().interrupted());
        trigger.run_now();
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1, "pending at arm: one run with no delivery");

        // A real stop drains a still-pending forced run: a shutdown is not a run.
        let (trigger, runner, stop) = trigger_with(DeliveryScript::new().interrupted());
        trigger.run_now();
        stop.stop();
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0, "a stop drains the pending run");

        // The idle read blocks on the wake child (`.blocked()`) until the run from this
        // thread flips it.
        let stop = StopToken::new();
        let source = Box::new(FakeWebhookSource::new(
            DeliveryScript::new().blocked(),
            stop.clone(),
        ));
        let blocked = source.entered();
        let trigger = Arc::new(WebhookTrigger::new(source, base()));
        let runner = Arc::new(CountingRunner::new());

        let t = Arc::clone(&trigger);
        let r = Arc::clone(&runner);
        let s = stop.clone();
        let driver = std::thread::spawn(move || t.drive(r.as_ref(), &FakeClock::new([]), &s));
        // Block until the source read has provably parked, so the run below lands
        // *during* the idle block rather than merely after a guessed pause.
        blocked.wait();
        trigger.run_now();
        driver.join().unwrap();
        assert_eq!(runner.runs(), 1, "woke while blocked: one run");
    }

    #[test]
    fn a_source_that_cannot_start_faults_the_service() {
        // The doorbell's address cannot be bound: the drive ends `Faulted` with the
        // adapter's reason verbatim (the supervisor parks the service `Crashed` with it),
        // never `Drained` — a service behind a doorbell nobody can ring must not read as
        // armed and healthy.
        const REASON: &str = "webhook: cannot bind 127.0.0.1:8787: Address already in use";
        let script = DeliveryScript::new().failed(REASON);
        let (trigger, runner, stop) = trigger_with(script);
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Faulted(REASON.to_owned())
        );
        assert_eq!(runner.runs(), 0, "a source that never started never runs");
    }

    #[test]
    fn an_endpoint_lost_after_a_run_faults_the_service() {
        // The other half: a doorbell that worked, rang once, and then lost its endpoint.
        // The drive must still fault rather than drain as if it had been stopped — a
        // drain here would pass over the endpoint's death in silence.
        const REASON: &str = "webhook: the endpoint on 127.0.0.1:8787 stopped: Bad file descriptor";
        let script = DeliveryScript::new().delivered().failed(REASON);
        let (trigger, runner, stop) = trigger_with(script);
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Faulted(REASON.to_owned())
        );
        assert_eq!(runner.runs(), 1, "the delivery before the death still ran");
    }

    #[test]
    fn a_run_is_passed_the_request_that_rang_and_a_forced_run_the_empty_one() {
        let request = WebhookRequest {
            method: "POST".into(),
            path: "/hook/***?source=forge".into(),
            body: "{\"msg\": \"fix ünï 日本 — it's\"}\r\n".into(),
            headers: [("x-forge-event".to_owned(), "push".to_owned())].into(),
        };
        let stop = StopToken::new();
        let script = DeliveryScript::new()
            .delivered_request(request.clone())
            .interrupted();
        let source = Box::new(FakeWebhookSource::new(script, stop.clone()));
        let trigger = WebhookTrigger::new(source, base());
        let runner = ScriptRunner::proceeding();
        trigger.run_now();
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        let passed: Vec<Option<Payload>> = runner.seen().into_iter().map(|c| c.payload).collect();
        assert_eq!(
            passed,
            [
                Some(Payload::Request(WebhookRequest::default())),
                Some(Payload::Request(request)),
            ]
        );
    }

    #[test]
    fn a_real_stop_while_blocked_does_not_run() {
        // A real shutdown arriving while blocked on the source: the loop must drain and
        // NOT run. The scripted source flips the real stop then returns Interrupted.
        let script = DeliveryScript::new().stop_then_interrupted();
        let (trigger, runner, stop) = trigger_with(script);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 0, "a real stop while blocked does not run");
    }
}
