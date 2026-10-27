//! The dashboard TCP transport's default port, applied by one function on both ends, so the
//! daemon's `bind { listen … }` and the client's `@host` agree on what a portless address
//! means.

use std::borrow::Cow;
use std::net::IpAddr;

/// The port the dashboard TCP transport binds and dials when the address omits one.
pub(crate) const DEFAULT_TOP_PORT: u16 = 8788;

/// Appends `:`[`DEFAULT_TOP_PORT`] to an address that carries no port: a bare IP (IPv6
/// re-bracketed so it parses back as a `SocketAddr`) or a bare hostname. Anything else passes
/// through. The `IpAddr` parse runs first, so an unbracketed `::1:9000` is an address, as
/// RFC 3986 requires.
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
    fn every_endpoint_spelling_dials_a_socket_address() {
        // A bare IP, v4 or v6, and a portless hostname (the spelling a human types: `afkd
        // @orion top` must dial `orion:8788`) gain the default port; an explicit port passes
        // through byte for byte, borrowed rather than reallocated. A bare IP is checked by
        // re-parsing the result as a `SocketAddr`, so the v6 bracketing is *proven* to be the
        // spelling `SocketAddr` accepts, not merely asserted to look right. `::1:9000` *is* a
        // valid IPv6 address, so it is a bare host, not host:port. Degenerate input takes the
        // same rule rather than a special case: there is nothing better to dial or bind, and
        // the bind's error quotes the operator's original `listen`. Pinned so each reading is
        // deliberate.
        let defaulted = |host: &str| format!("{host}:{DEFAULT_TOP_PORT}");
        let mut rows: Vec<(&str, Option<String>)> = [
            "0.0.0.0",
            "127.0.0.1",
            "198.51.100.39",
            "::1",
            "::",
            "2001:db8::1",
            "fe80::1ff:fe23:4567:890a",
        ]
        .into_iter()
        .map(|bare| (bare, None))
        .collect();
        for ported in [
            "0.0.0.0:9000",
            "127.0.0.1:8788",
            "[::1]:9000",
            "[2001:db8::1]:9000",
            "[::]:1",
            "orion:9000",
            "build-box.lan:8788",
        ] {
            rows.push((ported, Some(ported.to_string())));
        }
        for host in [
            "orion",
            "build-box.lan",
            "localhost",
            "a-very-long-host-name.internal.example.com",
            "1.2.3",
            "not-an-address",
            "",
            " ",
        ] {
            rows.push((host, Some(defaulted(host))));
        }
        rows.push(("::1:9000", Some("[::1:9000]:8788".to_string())));
        for (spelling, want) in rows {
            let resolved = with_default_port(spelling);
            assert_eq!(
                matches!(resolved, Cow::Borrowed(_)),
                resolved == spelling,
                "`{spelling}` is reallocated only when it changes"
            );
            match want {
                Some(want) => assert_eq!(resolved, want, "for `{spelling}`"),
                None => {
                    let addr: SocketAddr = resolved.parse().unwrap_or_else(|_| {
                        panic!("`{spelling}` normalized to an unparseable `{resolved}`")
                    });
                    assert_eq!(addr.port(), DEFAULT_TOP_PORT, "for `{spelling}`");
                    assert_eq!(
                        addr.ip(),
                        spelling.parse::<IpAddr>().unwrap(),
                        "for `{spelling}`"
                    );
                }
            }
        }
    }
}
