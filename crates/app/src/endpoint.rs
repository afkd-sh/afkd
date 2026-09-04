//! The dashboard TCP transport's default port (ADR-0060 §5/§6).
//!
//! Both ends of `afkd top`'s TCP wire name an address: the daemon's
//! `bind { listen … }` (parsed in `host.rs`) and the client's `afkd @<ip> top` /
//! `top { endpoint … }` (resolved in `top.rs`). Requiring an explicit `:port` on
//! both meant repeating the same number in two places, and the two ends could
//! silently disagree about which number that was.
//!
//! [`with_default_port`] is the one seam both sides normalize through, so
//! "portless" means the same thing on each: an address that carries no port —
//! a bare IP or a bare hostname — gains [`DEFAULT_TOP_PORT`], anything already
//! carrying a port is passed through untouched. The listener and the dialer
//! therefore agree by construction — there is a single constant, applied by a
//! single function.

use std::borrow::Cow;
use std::net::IpAddr;

/// The port the dashboard TCP transport binds and dials when the address omits
/// one. Distinct from the webhook trigger's `127.0.0.1:8787` (a different
/// subsystem, which keeps its own default).
pub(crate) const DEFAULT_TOP_PORT: u16 = 8788;

/// Normalize a dashboard TCP address, appending `:`[`DEFAULT_TOP_PORT`] when it
/// carries no port. Total and infallible — it only ever *adds* a port:
///
/// - A bare `IpAddr` (`0.0.0.0`, `::1`) has no port by definition, so it gains the
///   default; IPv6 is re-joined bracketed (`[::1]:8788`) so the result parses back
///   as a `SocketAddr`.
///
/// Note that an unbracketed `::1:9000` is a valid IPv6 address, so it reads as a
/// bare *address* and gains the default port — RFC 3986 already requires brackets to
/// disambiguate a v6 address from a host:port pair. The `IpAddr` parse running
/// *first* is what keeps that true: every bare v6 contains a `:`, so it is judged
/// as an address, never as a portless host.
pub(crate) fn with_default_port(addr: &str) -> Cow<'_, str> {
    match addr.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => Cow::Owned(format!("{ip}:{DEFAULT_TOP_PORT}")),
        Ok(IpAddr::V6(ip)) => Cow::Owned(format!("[{ip}]:{DEFAULT_TOP_PORT}")),
        Err(_) if !addr.contains(':') => Cow::Owned(format!("{addr}:{DEFAULT_TOP_PORT}")),
        Err(_) => Cow::Borrowed(addr),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn a_bare_ip_gains_the_default_port() {
        // Every result is checked by re-parsing it as a `SocketAddr` rather than
        // against a hand-written string, so the v6 bracketing is *proven* to be
        // the spelling `SocketAddr` accepts, not merely asserted to look right.
        for bare in [
            "0.0.0.0",
            "127.0.0.1",
            "198.51.100.39",
            "::1",
            "::",
            "2001:db8::1",
            "fe80::1ff:fe23:4567:890a",
        ] {
            let resolved = with_default_port(bare);
            let addr: SocketAddr = resolved
                .parse()
                .unwrap_or_else(|_| panic!("`{bare}` normalized to an unparseable `{resolved}`"));
            assert_eq!(addr.port(), DEFAULT_TOP_PORT, "for `{bare}`");
            assert_eq!(addr.ip(), bare.parse::<IpAddr>().unwrap(), "for `{bare}`");
        }
    }

    #[test]
    fn an_explicit_port_is_passed_through_byte_for_byte() {
        for ported in [
            "0.0.0.0:9000",
            "127.0.0.1:8788",
            "[::1]:9000",
            "[2001:db8::1]:9000",
            "[::]:1",
            "orion:9000",
            "build-box.lan:8788",
        ] {
            assert_eq!(with_default_port(ported), ported);
            assert!(
                matches!(with_default_port(ported), Cow::Borrowed(_)),
                "`{ported}` should not be reallocated"
            );
        }
    }

    #[test]
    fn a_portless_hostname_gains_the_default_port() {
        for host in [
            "orion",
            "build-box.lan",
            "localhost",
            "a-very-long-host-name.internal.example.com",
            "1.2.3",
            "not-an-address",
        ] {
            assert_eq!(
                with_default_port(host),
                format!("{host}:{DEFAULT_TOP_PORT}"),
                "for `{host}`"
            );
        }
        // Degenerate input takes the same rule rather than a special case: there is
        // nothing better to dial or bind either way, and the bind's error quotes the
        // operator's original `listen`, not this. Pinned so the reading is deliberate.
        for degenerate in ["", " "] {
            assert_eq!(
                with_default_port(degenerate),
                format!("{degenerate}:{DEFAULT_TOP_PORT}")
            );
        }
    }

    #[test]
    fn an_unbracketed_v6_with_a_trailing_number_reads_as_an_address() {
        // `::1:9000` *is* a valid IPv6 address, so it is a bare host, not host:port.
        // Pinned so the reading is deliberate rather than accidental.
        assert_eq!(with_default_port("::1:9000"), "[::1:9000]:8788");
    }
}
