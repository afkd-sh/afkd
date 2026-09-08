//! The `webhook` doorbell trigger: fire a service when an authenticated inbound
//! request arrives (ADR-0055) — the inbound sibling of the poll-based triggers.
//!
//! Structurally this is [`WatchTrigger`](crate::watch::WatchTrigger) with the
//! debounce machinery removed. It blocks on an injected
//! [`WebhookSource`](crate::webhooksource::WebhookSource) (defined in engine,
//! satisfied in `afkd-system` over a shared HTTP server, faked in tests) exactly the
//! way `watch` blocks on an [`FsWatch`](crate::fswatch::FsWatch), and it reuses the
//! same [`FireGate`]/[`FireSlot`] machinery for the operator `[t]` force-fire and the
//! §4 single-slot no-overlap rule. There is **no debounce**: each authenticated
//! delivery is one fire, and a delivery that lands mid-run coalesces to exactly one
//! follow-up via the [`FireSlot`], so — unlike `watch` — the loop needs no
//! [`Clock`] and no quiet-window timer.
//!
//! **Doorbell only.** A delivery carries no payload (the request body is ignored by
//! the adapter), so the trigger fires `on_trigger` with nothing from outside — the
//! smallest possible trust surface. Authentication (the capability-URL `id`) is done
//! by the adapter before a delivery ever reaches this loop.
//!
//! A source that cannot **start** ([`DeliveryOutcome::Failed`] — the address cannot be
//! bound) or that has **lost** its endpoint ends the drive with
//! [`DriveOutcome::Faulted`], so the supervisor parks the service `Crashed` with the
//! reason. The `Trigger::drive` contract requires it: draining instead would leave the
//! service looking armed and healthy behind a doorbell nobody can ring.

use crate::clock::Clock;
use crate::context::RunContext;
use crate::fire::{FireGate, FireSlot};
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::trigger::{DriveOutcome, Trigger};
use crate::webhooksource::{DeliveryOutcome, WebhookSource};

/// Fires a service when an authenticated inbound request arrives (ADR-0055): *block on
/// the source → run once → re-block*. A doorbell — the request body is ignored; a valid
/// delivery fires `on_trigger` exactly as [`IntervalTrigger`](crate::trigger::IntervalTrigger)
/// fires on a timer.
///
/// Owns the [`WebhookSource`] and the operator force-fire [`FireGate`]. The drive loop
/// is single-threaded and synchronous, so fires never overlap and the adapter's channel
/// makes the single-slot rule (ADR-0016 §4) hold without a cross-thread slot — identical
/// to `watch`, minus the debounce.
pub struct WebhookTrigger {
    source: Box<dyn WebhookSource + Send + Sync>,
    base: RunContext,
    /// The operator force-fire gate (`[t]`): a `request` wakes an idle trigger to run
    /// once, disambiguated from a real stop by the fire-scoped child token.
    gate: FireGate,
}

impl WebhookTrigger {
    /// A webhook trigger over `source`, building each run from `base`.
    pub fn new(source: Box<dyn WebhookSource + Send + Sync>, base: RunContext) -> Self {
        Self {
            source,
            base,
            gate: FireGate::new(),
        }
    }

    /// Run the webhook loop until `stop` is flipped (a [`DriveOutcome::Drained`]) or the
    /// source loses its endpoint (a [`DriveOutcome::Faulted`]). Each authenticated
    /// delivery fires once; a delivery buffered during an in-flight run coalesces into
    /// the single [`FireSlot`] and runs exactly once more (ADR-0016 §4).
    fn run(&self, runner: &(dyn StepsRunner + Sync), stop: &StopToken) -> DriveOutcome {
        let mut slot = FireSlot::new();
        loop {
            if stop.is_stopped() {
                // A real stop drains a still-pending force-fire — a shutdown is not a fire.
                self.gate.take();
                return DriveOutcome::Drained;
            }
            // An operator `[t]` force-fire (set between beats or in the UI-gate race)
            // runs once at the top of the beat, whatever the network does.
            if self.gate.take() {
                let _ = runner.run_once(&self.base.clone().with_stop(stop.clone()));
                continue;
            }
            // Idle: block on the source under the gate's wake child so an operator fire
            // wakes it at once (the child is flipped by `request`), while a real stop
            // still cascades in and drains.
            let wake = self.gate.begin_wait(stop);
            let outcome = self.source.next_delivery(&wake);
            self.gate.end_wait();
            match outcome {
                DeliveryOutcome::Fired => {
                    slot.mark();
                    if slot.take() {
                        let _ = runner.run_once(&self.base.clone().with_stop(stop.clone()));
                    }
                }
                DeliveryOutcome::Interrupted => {
                    // Distinguish a force-fire (the wake child flipped, but not the real
                    // stop) from a real stop / the source draining: a fire loops back so
                    // the top-of-loop `take` runs it; anything else ends the loop.
                    let forced = wake.is_stopped() && !stop.is_stopped();
                    if !forced {
                        self.gate.take();
                        return DriveOutcome::Drained;
                    }
                }
                // The source has no endpoint — it could not bind, or the one it had died
                // under it: fault the service rather than blocking forever on a doorbell
                // nobody can ring.
                DeliveryOutcome::Failed(reason) => {
                    self.gate.take();
                    return DriveOutcome::Faulted(reason);
                }
            }
        }
    }
}

impl Trigger for WebhookTrigger {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        _clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // No clock: a webhook has no debounce timer, so the supervisor's `&dyn Clock`
        // is unused (the doorbell fires on delivery, not on elapsed time).
        self.run(runner, stop)
    }

    fn fire(&self) {
        self.gate.request();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::testutil::{CountingRunner, DeliveryScript, FakeClock, FakeWebhookSource};
    use std::sync::Arc;

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// Build a webhook trigger over the scripted source.
    fn trigger_with(script: DeliveryScript) -> (WebhookTrigger, CountingRunner, StopToken) {
        let stop = StopToken::new();
        let source = Box::new(FakeWebhookSource::new(script, stop.clone()));
        let trigger = WebhookTrigger::new(source, base());
        (trigger, CountingRunner::new(), stop)
    }

    #[test]
    fn a_single_delivery_fires_once_then_drains() {
        // One authenticated delivery rings the doorbell → exactly one fire, then the
        // source drains.
        let script = DeliveryScript::new().fired().interrupted();
        let (trigger, runner, stop) = trigger_with(script);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1, "one delivery fires exactly once");
    }

    #[test]
    fn deliveries_during_a_run_coalesce_to_one_follow_up() {
        // Single-slot no-overlap (§4): a first delivery fires once; while that run is
        // "in flight" the adapter buffers a second delivery, which the next read drains
        // into exactly ONE follow-up fire. The last fire is never dropped.
        let script = DeliveryScript::new().fired().fired().interrupted();
        let (trigger, runner, stop) = trigger_with(script);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(
            runner.runs(),
            2,
            "a delivery during a run produces exactly one follow-up; none dropped"
        );
    }

    #[test]
    fn stop_during_an_idle_block_drains_promptly() {
        // The source returns Interrupted immediately (the stop seam at the source): the
        // loop ends with no fire.
        let script = DeliveryScript::new().interrupted();
        let (trigger, runner, stop) = trigger_with(script);
        stop.stop();
        // A drain is a drain, never a fault: this kind never fails its own service.
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0);
    }

    #[test]
    fn a_pending_force_fire_runs_once_at_the_top_of_the_beat() {
        // An operator `[t]` force-fire on an idle webhook service runs once, whatever the
        // network does. A pre-`fire()` is taken at the top of the first beat (before any
        // source read); the exhausted source then drains the loop. Exactly one run.
        let (trigger, runner, stop) = trigger_with(DeliveryScript::new().interrupted());
        trigger.fire();
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1, "a forced fire runs once with no delivery");
    }

    #[test]
    fn a_force_fire_while_idle_blocked_wakes_and_runs_once() {
        // A fire that arrives while the webhook is BLOCKED on an idle source read wakes it
        // immediately (the gate flips the wait's child), and it runs once — then the
        // exhausted source drains. The idle read blocks on the wake child (`.blocked()`)
        // until the fire from the other thread flips it.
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
        // Block until the source read has provably parked, so the fire below lands
        // *during* the idle block rather than merely after a guessed pause.
        blocked.wait();
        trigger.fire();
        driver.join().unwrap();

        assert_eq!(
            runner.runs(),
            1,
            "an idle-blocked webhook wakes on `[t]` and runs once"
        );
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
            DriveOutcome::Faulted(REASON.to_string())
        );
        assert_eq!(runner.runs(), 0, "a source that never started never fires");
    }

    #[test]
    fn an_endpoint_lost_after_a_fire_faults_the_service() {
        // The other half: a doorbell that worked, rang once, and then lost its endpoint.
        // The drive must still fault rather than drain as if it had been stopped — a
        // drain here is exactly the silence the endpoint's death used to have.
        const REASON: &str = "webhook: the endpoint on 127.0.0.1:8787 stopped: Bad file descriptor";
        let script = DeliveryScript::new().fired().failed(REASON);
        let (trigger, runner, stop) = trigger_with(script);
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Faulted(REASON.to_string())
        );
        assert_eq!(
            runner.runs(),
            1,
            "the delivery before the death still fired"
        );
    }

    #[test]
    fn a_real_stop_while_blocked_does_not_fire() {
        // A real shutdown arriving while blocked on the source: the loop must drain and
        // NOT fire. The scripted source flips the real stop then returns Interrupted.
        let script = DeliveryScript::new().stop_then_interrupted();
        let (trigger, runner, stop) = trigger_with(script);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 0, "a real stop while blocked does not fire");
    }
}
