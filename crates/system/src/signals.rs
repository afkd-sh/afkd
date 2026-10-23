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
                seen.lock().unwrap_or_else(|p| p.into_inner()).push(name)
            }))
            .expect("install")
        };
        let reload_is_empty = || {
            let reloads = listener.reload_rx.lock().unwrap_or_else(|p| p.into_inner());
            reloads.try_recv().is_err()
        };
        for signal in [Signal::SIGINT, Signal::SIGTERM] {
            raise(signal).expect("raise");
            // Blocks only until the forwarding thread relays the signal.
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
                .unwrap_or_else(|p| p.into_inner())
                .try_recv()
                .is_err(),
            "SIGHUP also landed on the interrupt channel",
        );
        // An in-process `request_reload` feeds the same channel a SIGHUP does — the seam
        // a `reload` wire command routes into (ADR-0060 §2).
        listener.request_reload();
        assert_eq!(listener.next_reload(), Reload);
        assert_eq!(
            *seen.lock().unwrap_or_else(|p| p.into_inner()),
            ["SIGINT", "SIGTERM", "SIGHUP"]
        );
    }
}
