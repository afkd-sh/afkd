//! Who a sandbox's proxy serves (ADR-0084 §5): only the connections its own supervisor
//! made. The supervisor makes every `connect` of the sandbox, so for one to the proxy it
//! notes the address and port the connection comes from, and the proxy takes a client from
//! a noted address and turns any other away: a process outside the sandbox, another
//! sandbox's included, cannot use the names this one lists, even from the same port on
//! another loopback address. No client has to send anything for it, so a tool that drops a
//! proxy URL's credentials still gets through. An address counts in its canonical form: the
//! supervisor reads a dual-stack client's socket at `::ffff:127.0.0.1`, where the proxy's
//! IPv4 listener sees the same client at `127.0.0.1`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The source addresses of the connections to the proxy the supervisor made and the proxy has
/// not yet taken.
#[derive(Debug, Default)]
pub(crate) struct Admitted {
    /// The noted addresses.
    addresses: Mutex<HashSet<SocketAddr>>,
    /// Woken on every note, for a proxy that accepted a connection before it was noted.
    noted: Condvar,
}

impl Admitted {
    /// Notes that the supervisor made a connection to the proxy from `from`.
    pub(crate) fn note(&self, from: SocketAddr) {
        self.addresses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(canonical(from));
        self.noted.notify_all();
    }

    /// Whether the connection from `from` is one the supervisor made, waiting up to `wait`
    /// for its note, since the kernel can hand the proxy a loopback connection before the
    /// supervisor's `connect` returns. An address taken is forgotten, so a later connection
    /// that reuses it needs a note of its own.
    pub(crate) fn take(&self, from: SocketAddr, wait: Duration) -> bool {
        let from = canonical(from);
        let deadline = Instant::now() + wait;
        let mut addresses = self
            .addresses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if addresses.remove(&from) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            addresses = self
                .noted
                .wait_timeout(addresses, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// `address` with an IPv4-mapped IPv6 address as its IPv4 address.
fn canonical(address: SocketAddr) -> SocketAddr {
    SocketAddr::new(address.ip().to_canonical(), address.port())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn at(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_noted_address_is_taken_once_and_an_unnoted_one_never() {
        let admitted = Admitted::default();
        admitted.note(at("127.0.0.1:40001"));
        assert!(admitted.take(at("127.0.0.1:40001"), Duration::ZERO));
        assert!(
            !admitted.take(at("127.0.0.1:40001"), Duration::ZERO),
            "taken twice"
        );
        assert!(!admitted.take(at("127.0.0.1:40002"), Duration::from_millis(50)));
    }

    #[test]
    fn the_same_port_from_another_loopback_address_is_not_admitted() {
        // A sibling that binds 127.0.0.2 on the supervisor's port and waits first does not
        // win the supervisor's note.
        let admitted = Arc::new(Admitted::default());
        let sibling = Arc::clone(&admitted);
        let waiting =
            thread::spawn(move || sibling.take(at("127.0.0.2:40003"), Duration::from_millis(300)));
        thread::sleep(Duration::from_millis(50));
        admitted.note(at("127.0.0.1:40003"));
        assert!(!waiting.join().unwrap(), "the sibling was admitted");
        assert!(
            admitted.take(at("127.0.0.1:40003"), Duration::ZERO),
            "the note is still there"
        );
    }

    #[test]
    fn a_v4_mapped_address_and_its_ipv4_form_are_one_address() {
        // The supervisor notes a dual-stack client's connection in its IPv6 form, while the
        // proxy's IPv4 listener sees the IPv4 one; either way round, it is one address.
        let admitted = Admitted::default();
        admitted.note(at("[::ffff:127.0.0.1]:40005"));
        assert!(admitted.take(at("127.0.0.1:40005"), Duration::ZERO));
        admitted.note(at("127.0.0.1:40006"));
        assert!(admitted.take(at("[::ffff:127.0.0.1]:40006"), Duration::ZERO));
        // Another loopback address in either form is still another address.
        admitted.note(at("[::ffff:127.0.0.1]:40007"));
        assert!(!admitted.take(at("127.0.0.2:40007"), Duration::ZERO));
        assert!(!admitted.take(at("[::ffff:127.0.0.2]:40007"), Duration::ZERO));
    }

    #[test]
    fn a_note_after_the_accept_still_admits() {
        let admitted = Arc::new(Admitted::default());
        let late = Arc::clone(&admitted);
        let noter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            late.note(at("127.0.0.1:40004"));
        });
        assert!(admitted.take(at("127.0.0.1:40004"), Duration::from_secs(5)));
        noter.join().unwrap();
    }
}
