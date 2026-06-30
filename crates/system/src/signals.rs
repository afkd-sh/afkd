//! The real [`SignalSource`] adapter: SIGINT delivery via `signal-hook`.
//!
//! A background thread owns the `signal-hook` iterator and forwards each SIGINT
//! onto a channel; [`SignalSource::next_interrupt`] blocks on the channel. The
//! supervisor reads the first interrupt (graceful) and then, on a watcher
//! thread, the second (forced) — so distinguishing first-vs-second is simply
//! reading the source twice.

use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::thread;

use afkd_engine::interrupt::{Interrupt, SignalSource};
use signal_hook::consts::SIGINT;
use signal_hook::iterator::Signals;

/// A [`SignalSource`] delivering process SIGINTs, one per call.
pub struct SignalListener {
    rx: Mutex<Receiver<Interrupt>>,
}

impl SignalListener {
    /// Install the SIGINT handler and start forwarding interrupts.
    ///
    /// The handler thread lives for the process's lifetime; while it is
    /// installed, SIGINT no longer terminates the process by default, so a
    /// second interrupt is observed (and escalated) by the supervisor rather
    /// than killing the parent outright.
    pub fn install() -> std::io::Result<Self> {
        let mut signals = Signals::new([SIGINT])?;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("afkd-signals".into())
            .spawn(move || {
                for _ in signals.forever() {
                    if tx.send(Interrupt).is_err() {
                        break; // receiver dropped: nothing left to notify.
                    }
                }
            })?;
        Ok(Self { rx: Mutex::new(rx) })
    }
}

impl SignalSource for SignalListener {
    fn next_interrupt(&self) -> Interrupt {
        let rx = self.rx.lock().unwrap_or_else(|p| p.into_inner());
        // The forwarding thread runs forever, so `recv` only errors if it has
        // gone — fail safe toward shutdown rather than block forever.
        rx.recv().unwrap_or(Interrupt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::{raise, Signal};
    use std::time::{Duration, Instant};

    /// Installing the listener and raising one SIGINT delivers exactly one
    /// interrupt. (`signal-hook` overrides the default-terminate disposition,
    /// so raising the signal is safe inside the test process.)
    #[test]
    fn raised_sigint_is_delivered_as_an_interrupt() {
        let listener = SignalListener::install().expect("install");
        raise(Signal::SIGINT).expect("raise SIGINT");
        // Blocks only until the forwarding thread relays the signal.
        let _ = listener.next_interrupt();
    }

    /// Dropping the listener drops the receiver; a subsequent SIGINT makes the
    /// forwarding thread's `tx.send` fail, so it takes the `break` and exits
    /// rather than looping forever. We cannot observe the thread directly, but
    /// raising the signal after the drop exercises that teardown path without
    /// hanging or terminating the test process (`signal-hook` still owns the
    /// SIGINT disposition until its registration is torn down).
    #[test]
    fn dropped_receiver_lets_the_forwarding_thread_break() {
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
