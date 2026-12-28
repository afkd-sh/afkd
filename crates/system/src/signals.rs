//! The real [`SignalSource`] adapter over `signal-hook`: SIGINT and SIGTERM each forward
//! one [`Interrupt::Signal`], so `systemctl stop` drains as `Ctrl-C` does, and SIGHUP a
//! [`Reload`] on a separate depth-one channel, so an unread flood coalesces to one.

use std::ffi::c_int;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use afkd_engine::interrupt::{Interrupt, SignalSource};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

/// A hook the forwarder calls with each delivered signal's name before forwarding it, so
/// the daemon can log which signal arrived. Must not block or panic.
pub type SignalObserver = Arc<dyn Fn(&'static str) + Send + Sync>;

/// One reload request (a coalesced SIGHUP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reload;

/// A [`SignalSource`] delivering process shutdown interrupts (SIGINT/SIGTERM),
/// one per call, plus coalesced reload requests (SIGHUP) on a side channel.
#[derive(Debug)]
pub struct SignalListener {
    rx: Mutex<Receiver<Interrupt>>,
    reload_rx: Mutex<Receiver<Reload>>,
    /// A retained reload sender, so a `reload` wire command feeds the same coalescing channel
    /// SIGHUP does.
    reload_tx: SyncSender<Reload>,
}

impl SignalListener {
    /// [`install_with_observer`](Self::install_with_observer) observing nothing, for a test.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a handler that cannot be registered.
    #[cfg(any(test, feature = "testutil"))]
    pub fn install() -> std::io::Result<Self> {
        Self::install_with_observer(Arc::new(|_| {}))
    }

    /// Installs the shutdown and reload handlers and starts forwarding, naming each delivered
    /// signal to `observer` first. While installed none of these signals takes its default
    /// disposition, so a second SIGINT escalates through the supervisor rather than killing
    /// the process.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a handler that cannot be registered.
    pub fn install_with_observer(observer: SignalObserver) -> std::io::Result<Self> {
        Self::listen(&[SIGINT, SIGTERM, SIGHUP], observer)
    }

    /// Installs the shutdown handlers alone, for a script run in the foreground (reference
    /// §18.3): SIGHUP keeps its default, so closing the terminal still ends the process.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a handler that cannot be registered.
    pub fn install_interrupts() -> std::io::Result<Self> {
        Self::listen(&[SIGINT, SIGTERM], Arc::new(|_| {}))
    }

    /// Takes over `handled`, a subset of SIGINT, SIGTERM and SIGHUP, and forwards each.
    fn listen(handled: &[c_int], observer: SignalObserver) -> std::io::Result<Self> {
        let mut signals = Signals::new(handled)?;
        let (tx, rx) = mpsc::channel();
        // A depth-one channel with a dropping `try_send` coalesces SIGHUPs and caps memory
        // when nothing reads it.
        let (reload_tx, reload_rx): (SyncSender<Reload>, Receiver<Reload>) = mpsc::sync_channel(1);
        let request_tx = reload_tx.clone();
        thread::Builder::new()
            .name("afkd-signals".into())
            .spawn(move || {
                for signal in signals.forever() {
                    match signal {
                        SIGHUP => {
                            observer("SIGHUP");
                            let _ = reload_tx.try_send(Reload);
                        }
                        // SIGINT and SIGTERM both mean "shut down".
                        sig => {
                            observer(if sig == SIGINT { "SIGINT" } else { "SIGTERM" });
                            if tx.send(Interrupt::Signal).is_err() {
                                break; // the interrupt receiver is gone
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

    /// Requests a config reload from within the process, through the same coalescing channel
    /// as SIGHUP, so the two are indistinguishable downstream.
    pub fn request_reload(&self) {
        let _ = self.reload_tx.try_send(Reload);
    }

    /// Blocks until the next reload request. Returns even if the forwarder has gone, so a loop
    /// on this never blocks forever after teardown.
    pub fn next_reload(&self) -> Reload {
        let reload_rx = self
            .reload_rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        reload_rx.recv().unwrap_or(Reload)
    }
}

impl SignalSource for SignalListener {
    fn next_interrupt(&self) -> Interrupt {
        let rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
        // Fail toward shutdown rather than block forever if the forwarder is gone.
        rx.recv().unwrap_or(Interrupt::Signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::{raise, Signal};

    /// Each signal lands on its own channel and nowhere else: SIGINT and SIGTERM on the
    /// **interrupt** channel, so a `Ctrl-C` and a `systemctl stop` both drain the
    /// supervisor gracefully, and SIGHUP on the **reload** channel, so a headless daemon
    /// reloads on `kill -HUP` instead of shutting down. (`signal-hook` overrides the
    /// default dispositions, so raising them is safe inside the test process.)
    ///
    /// The channel a signal did *not* go to carries the proof: `next_interrupt` is
    /// infallible by construction, and routing SIGHUP to both channels would still
    /// satisfy `next_reload` — and terminate the daemon. The observer names each signal
    /// before it is forwarded (ADR-0065), so a caller can tell SIGINT from SIGTERM
    /// although the `SignalSource` seam collapses them. Signals are process-global, so
    /// this is the one test in the binary that raises any.
    #[test]
    fn each_signal_lands_on_its_own_channel() {
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = {
            let seen = Arc::clone(&seen);
            SignalListener::install_with_observer(Arc::new(move |name| {
                seen.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(name);
            }))
            .expect("install")
        };
        let reload_is_empty = || {
            let reloads = listener
                .reload_rx
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            reloads.try_recv().is_err()
        };
        for signal in [Signal::SIGINT, Signal::SIGTERM] {
            raise(signal).expect("raise");
            // This blocks only until the forwarding thread relays the signal.
            listener.next_interrupt();
            assert!(
                reload_is_empty(),
                "{signal:?} also landed on the reload channel"
            );
        }
        raise(Signal::SIGHUP).expect("raise SIGHUP");
        assert_eq!(listener.next_reload(), Reload);
        assert!(
            listener
                .rx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .try_recv()
                .is_err(),
            "SIGHUP also landed on the interrupt channel",
        );
        // An in-process `request_reload` feeds the same channel a SIGHUP does — the seam
        // a `reload` wire command routes into (ADR-0060 §2).
        listener.request_reload();
        assert_eq!(listener.next_reload(), Reload);
        assert_eq!(
            *seen.lock().unwrap_or_else(PoisonError::into_inner),
            ["SIGINT", "SIGTERM", "SIGHUP"]
        );
    }
}
