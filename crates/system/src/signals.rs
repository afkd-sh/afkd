//! The real [`SignalSource`] adapter: shutdown (SIGINT/SIGTERM) and reload
//! (SIGHUP) delivery via `signal-hook`.
//!
//! A background thread owns the `signal-hook` iterator and routes each signal:
//! **SIGINT** and **SIGTERM** both forward one [`Interrupt::Signal`] onto the interrupt
//! channel ([`SignalSource::next_interrupt`] blocks on it), so the supervisor's
//! shutdown machine drains on either — a `systemctl stop` (SIGTERM) gets the
//! same graceful drain as a `Ctrl-C` (SIGINT). Reading the source twice
//! distinguishes the first interrupt (graceful) from the second (forced).
//! **SIGHUP** forwards a [`Reload`] onto a separate, *coalescing* channel
//! ([`SignalListener::next_reload`]) so a headless daemon can re-read its config
//! without a restart (ADR-0028's cold reload, driven by a signal instead of the
//! TUI's `Ctrl-R`). A surface that never reads the reload channel (the TUI)
//! simply ignores SIGHUP; the bounded channel keeps at most one pending reload
//! so an unread flood cannot grow unboundedly.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use afkd_engine::interrupt::{Interrupt, SignalSource};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// A hook the forwarder thread calls with each delivered signal's name (`"SIGINT"`,
/// `"SIGTERM"`, `"SIGHUP"`) **before** it forwards the interrupt/reload, so a caller can
/// name which signal arrived without changing the [`SignalSource`] contract (which
/// collapses SIGINT/SIGTERM into one [`Interrupt::Signal`]). The headless daemon uses it to
/// record the signal in its `daemon.log` (ADR-0065); [`install`](SignalListener::install)
/// passes a no-op, so every existing caller is unchanged. Must not block or panic — it
/// runs on the signal-forwarding thread.
pub type SignalObserver = Arc<dyn Fn(&'static str) + Send + Sync>;

/// A single reload request delivered by [`SignalListener::next_reload`] (one
/// SIGHUP, coalesced). The headless run loop re-reads and reconciles its config
/// on each; the interactive dashboard never reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reload;

/// A [`SignalSource`] delivering process shutdown interrupts (SIGINT/SIGTERM),
/// one per call, plus coalesced reload requests (SIGHUP) on a side channel.
pub struct SignalListener {
    rx: Mutex<Receiver<Interrupt>>,
    reload_rx: Mutex<Receiver<Reload>>,
    /// A retained clone of the reload sender so an in-process caller
    /// ([`request_reload`](SignalListener::request_reload)) can feed the *same*
    /// coalescing channel SIGHUP does — the seam a `reload` wire command routes
    /// into (ADR-0060 §2). The forwarder thread keeps its own clone.
    reload_tx: SyncSender<Reload>,
}

impl SignalListener {
    /// Install the shutdown (SIGINT/SIGTERM) and reload (SIGHUP) handlers and
    /// start forwarding.
    ///
    /// The handler thread lives for the process's lifetime; while it is
    /// installed, none of these signals take their default disposition, so a
    /// second SIGINT/SIGTERM is observed (and escalated) by the supervisor
    /// rather than killing the parent outright, and a SIGHUP reloads rather than
    /// terminating.
    pub fn install() -> std::io::Result<Self> {
        Self::install_with_observer(Arc::new(|_| {}))
    }

    /// [`install`](Self::install) that also names each delivered signal to `observer`
    /// before forwarding it (ADR-0065), for a caller that logs which signal arrived. The
    /// routing is otherwise identical: SIGINT/SIGTERM → one [`Interrupt::Signal`], SIGHUP → a
    /// coalesced [`Reload`].
    pub fn install_with_observer(observer: SignalObserver) -> std::io::Result<Self> {
        let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
        let (tx, rx) = mpsc::channel();
        // Reload is edge-coalescing: N SIGHUPs between two `next_reload` reads
        // collapse to (at most) one pending reload. A bounded depth-1 channel
        // with a dropping `try_send` gives exactly that, and caps memory when the
        // reload channel is never read (the TUI ignores SIGHUP).
        let (reload_tx, reload_rx): (SyncSender<Reload>, Receiver<Reload>) = mpsc::sync_channel(1);
        // Keep a clone for in-process reload requests (the `reload` wire command);
        // the forwarder thread moves the original.
        let request_tx = reload_tx.clone();
        thread::Builder::new()
            .name("afkd-signals".into())
            .spawn(move || {
                for signal in signals.forever() {
                    match signal {
                        SIGHUP => {
                            observer("SIGHUP");
                            // Drop on a full (already-pending) channel — coalesce.
                            let _ = reload_tx.try_send(Reload);
                        }
                        // SIGINT and SIGTERM both mean "shut down": one interrupt each,
                        // named for the observer before forwarding (a bare `_` for any
                        // other registered signal, though only these three are).
                        sig => {
                            observer(if sig == SIGINT { "SIGINT" } else { "SIGTERM" });
                            if tx.send(Interrupt::Signal).is_err() {
                                break; // interrupt receiver dropped: nothing left to notify.
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            rx: Mutex::new(rx),
            reload_rx: Mutex::new(reload_rx),
            reload_tx: request_tx,
        })
    }

    /// Request a config reload from within the process, feeding the *same*
    /// coalescing channel a SIGHUP does (ADR-0060 §2): a `reload` wire command routes
    /// here so a client-driven reload and a SIGHUP are indistinguishable downstream.
    /// Best-effort and non-blocking — a `try_send` onto the depth-1 channel drops on a
    /// full (already-pending) channel, coalescing exactly as the SIGHUP arm does.
    pub fn request_reload(&self) {
        let _ = self.reload_tx.try_send(Reload);
    }

    /// Block until the next reload request (SIGHUP) arrives. Coalesced: a burst
    /// of SIGHUPs delivered while no reader was waiting yields a single reload.
    /// Returns even if the forwarding thread has gone (fail toward "no reload"),
    /// so a caller looping on this never blocks forever after teardown.
    pub fn next_reload(&self) -> Reload {
        let reload_rx = self.reload_rx.lock().unwrap_or_else(|p| p.into_inner());
        reload_rx.recv().unwrap_or(Reload)
    }
}

impl SignalSource for SignalListener {
    fn next_interrupt(&self) -> Interrupt {
        let rx = self.rx.lock().unwrap_or_else(|p| p.into_inner());
        // The forwarding thread runs forever, so `recv` only errors if it has
        // gone — fail safe toward shutdown rather than block forever.
        rx.recv().unwrap_or(Interrupt::Signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::{raise, Signal};
    use std::time::{Duration, Instant};

    /// Serialises the signal tests **against each other**. Signal delivery is
    /// process-global: `raise()` and the installed `signal-hook` handler are not scoped to
    /// the test that installed a listener, so a sibling test's raised signal fans out to
    /// *every* live listener in the process. Run in parallel, a sibling's SIGINT could
    /// satisfy `observer_names_each_signal`'s `next_interrupt` wait before its own signal
    /// was observed, letting it race ahead and assert a name not yet recorded. There is no
    /// per-test isolation for a process-global signal (no `$HOME`/port equivalent), so the
    /// cause fix is to hold this guard for the body of each test that raises a signal —
    /// only one test's raises are ever in flight. Do **not** parallelise these back.
    static SIGNAL_TESTS: Mutex<()> = Mutex::new(());

    /// Take the [`SIGNAL_TESTS`] guard, recovering it if a prior test panicked while
    /// holding it (the repo's standard poison-recovery idiom).
    fn signal_guard() -> std::sync::MutexGuard<'static, ()> {
        SIGNAL_TESTS.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// SIGINT and SIGTERM are both delivered on the **interrupt** channel and
    /// nowhere else, so a `Ctrl-C` and a `systemctl stop` both drain the supervisor
    /// gracefully rather than hard-killing it. (`signal-hook` overrides the
    /// default-terminate disposition, so raising them is safe inside the test
    /// process.)
    ///
    /// The channel the signal did *not* go to is what carries the proof: the return
    /// value cannot, because `next_interrupt` is infallible by construction — it
    /// answers `Interrupt::Signal` even when the forwarding thread is gone — so asserting
    /// on it would restate the signature, not the routing.
    #[test]
    fn sigint_and_sigterm_are_delivered_on_the_interrupt_channel_only() {
        for signal in [Signal::SIGINT, Signal::SIGTERM] {
            let _guard = signal_guard();
            let listener = SignalListener::install().expect("install");
            raise(signal).expect("raise");
            // Blocks only until the forwarding thread relays the signal.
            listener.next_interrupt();
            assert!(
                listener
                    .reload_rx
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .try_recv()
                    .is_err(),
                "{signal:?} must not also land on the reload channel",
            );
        }
    }

    /// The observer names each delivered signal (ADR-0065) before it is forwarded, so a
    /// caller can distinguish SIGINT/SIGTERM/SIGHUP (the `SignalSource` seam collapses the
    /// first two into a bare interrupt). Raising each in turn, then reading its channel,
    /// guarantees the observer saw that signal's name by the time the read returns (the
    /// observer runs *before* the forward). Asserted by containment, not exact contents:
    /// signals are process-global, so a sibling test raising in parallel may add its own
    /// names to the record — which does not weaken "each of the three is distinguishable".
    #[test]
    fn observer_names_each_signal() {
        let _guard = signal_guard();
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = {
            let seen = Arc::clone(&seen);
            SignalListener::install_with_observer(Arc::new(move |name| {
                seen.lock().unwrap_or_else(|p| p.into_inner()).push(name)
            }))
            .expect("install")
        };
        raise(Signal::SIGINT).expect("raise SIGINT");
        let _ = listener.next_interrupt();
        raise(Signal::SIGTERM).expect("raise SIGTERM");
        let _ = listener.next_interrupt();
        raise(Signal::SIGHUP).expect("raise SIGHUP");
        let _ = listener.next_reload();
        let names = seen.lock().unwrap_or_else(|p| p.into_inner());
        for expected in ["SIGINT", "SIGTERM", "SIGHUP"] {
            assert!(
                names.contains(&expected),
                "the observer named {expected}: {names:?}"
            );
        }
    }

    /// SIGHUP is routed to the reload channel and **not** the interrupt channel, so
    /// a headless daemon reloads its config on `kill -HUP` instead of shutting down.
    /// The negative half is the load-bearing one — routing SIGHUP to both channels
    /// would still satisfy `next_reload`, and would terminate the daemon.
    #[test]
    fn raised_sighup_is_delivered_as_a_reload_and_not_an_interrupt() {
        let _guard = signal_guard();
        let listener = SignalListener::install().expect("install");
        raise(Signal::SIGHUP).expect("raise SIGHUP");
        // Blocks only until the forwarding thread relays the reload.
        assert_eq!(listener.next_reload(), Reload);
        assert!(
            listener
                .rx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .try_recv()
                .is_err(),
            "SIGHUP must not also land on the interrupt channel",
        );
    }

    /// An in-process `request_reload` feeds the same channel a SIGHUP does, so
    /// `next_reload` returns a reload with no signal raised — the seam a `reload`
    /// wire command routes into (ADR-0060 §2).
    #[test]
    fn request_reload_delivers_a_reload() {
        let _guard = signal_guard();
        let listener = SignalListener::install().expect("install");
        listener.request_reload();
        assert_eq!(listener.next_reload(), Reload);
    }

    /// Dropping the listener drops the receiver; a subsequent SIGINT makes the
    /// forwarding thread's `tx.send` fail, so it takes the `break` and exits
    /// rather than looping forever. We cannot observe the thread directly, but
    /// raising the signal after the drop exercises that teardown path without
    /// hanging or terminating the test process (`signal-hook` still owns the
    /// SIGINT disposition until its registration is torn down).
    #[test]
    fn dropped_receiver_lets_the_forwarding_thread_break() {
        let _guard = signal_guard();
        let listener = SignalListener::install().expect("install");
        // Drain any spurious interrupt then drop, closing the channel.
        drop(listener);
        // Give the forwarding thread a moment to park in `forever()`.
        let deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < deadline {
            std::thread::yield_now();
        }
        // This send-into-a-dropped-receiver drives the `break` arm.
        raise(Signal::SIGINT).expect("raise SIGINT");
        // Let the thread observe the send error and exit.
        let deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < deadline {
            std::thread::yield_now();
        }
    }

    /// A poisoned `rx` mutex (a thread panicked mid-lock) must not wedge the
    /// source: `next_interrupt` recovers the guard via `into_inner` and keeps
    /// reading. We poison it deterministically, then deliver one SIGINT to
    /// prove the recovered receiver still yields the interrupt.
    #[test]
    fn a_poisoned_lock_is_recovered_when_reading() {
        let _guard = signal_guard();
        let listener = SignalListener::install().expect("install");
        // Poison the mutex by panicking while it is held.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = listener.rx.lock().expect("first lock is uncontended");
            panic!("intentional panic to poison the rx mutex");
        }));
        assert!(poisoned.is_err(), "the helper closure panicked as set up");
        assert!(listener.rx.is_poisoned(), "the mutex is now poisoned");
        // Deliver an interrupt and read it through the recovered (poisoned) lock.
        raise(Signal::SIGINT).expect("raise SIGINT");
        let _ = listener.next_interrupt();
    }
}
