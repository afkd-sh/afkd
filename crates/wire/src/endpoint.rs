//! The dashboard TCP transport's default port, applied by one function on both ends, so the
//! daemon's `bind { listen … }` and the client's `@host` agree on what a portless address
//! means.

use std::borrow::Cow;
use std::net::IpAddr;

/// The port the dashboard TCP transport binds and dials when the address omits one, the one
/// a daemon call's endpoint takes too.
pub const DEFAULT_TOP_PORT: u16 = afkd_lang::DEFAULT_PORT;

/// Appends `:`[`DEFAULT_TOP_PORT`] to an address that carries no port: a bare IP (IPv6
/// re-bracketed so it parses back as a `SocketAddr`) or a bare hostname. Anything else passes
/// through. The `IpAddr` parse runs first, so an unbracketed `::1:9000` is an address, as
/// RFC 3986 requires.
#[must_use]
pub fn with_default_port(addr: &str) -> Cow<'_, str> {
    match addr.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => Cow::Owned(format!("{ip}:{DEFAULT_TOP_PORT}")),
        Ok(IpAddr::V6(ip)) => Cow::Owned(format!("[{ip}]:{DEFAULT_TOP_PORT}")),
        Err(_) if !addr.contains(':') => Cow::Owned(format!("{addr}:{DEFAULT_TOP_PORT}")),
        Err(_) => Cow::Borrowed(addr),
    }
}

/// Resolves the `<host[:port]>` arg to the TCP address `afkd top` dials, or `None` for the
/// local UDS. Normalized through [`with_default_port`] here, so the dial and every message name
/// the same `host:port`. Shared by `afkd top` and the one-shot verbs' dial, so the two cannot
/// drift.
#[must_use]
pub fn resolve_target(arg: Option<String>) -> Option<String> {
    arg.map(|addr| with_default_port(&addr).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    /// Every spelling of an endpoint the CLI is given, with what it resolves to: `None` for
    /// a bare IP, which re-parses as a `SocketAddr` on the default port.
    fn every_spelling() -> Vec<(&'static str, Option<String>)> {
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
            rows.push((ported, Some(ported.to_owned())));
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
        rows.push(("::1:9000", Some("[::1:9000]:8788".to_owned())));
        rows
    }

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
        for (spelling, want) in every_spelling() {
            let resolved = with_default_port(spelling);
            assert_eq!(
                matches!(resolved, Cow::Borrowed(_)),
                resolved == spelling,
                "`{spelling}` is reallocated only when it changes"
            );
            if let Some(want) = want {
                assert_eq!(resolved, want, "for `{spelling}`");
            } else {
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

    #[test]
    fn a_daemon_call_dials_every_endpoint_the_cli_dials_at_the_same_address() {
        // The language reads `afkd.connect`'s endpoint on its own, so a script and `afkd
        // @host` could part ways: every spelling the CLI dials, the call dials alike, and the
        // empty ones the CLI passes through unchecked are the call's error.
        for (spelling, _) in every_spelling() {
            let cli = with_default_port(spelling);
            match afkd_lang::daemon_endpoint(spelling) {
                Ok(dialled) => assert_eq!(dialled, cli, "for `{spelling}`"),
                Err(why) => assert!(
                    spelling.trim().is_empty(),
                    "`{spelling}` dials {cli} from the CLI, but a call refuses it: {why}"
                ),
            }
        }
    }

    #[test]
    fn resolve_target_normalizes_the_arg() {
        // No arg ⇒ UDS. The table over `with_default_port` is `endpoint.rs`'s; what is proven
        // here is that `resolve_target` routes through it.
        let port = DEFAULT_TOP_PORT;
        let rows = [
            (None, None),
            (Some("arg-host:2"), Some("arg-host:2".to_owned())),
            (Some("198.51.100.39"), Some(format!("198.51.100.39:{port}"))),
            (
                Some("198.51.100.39:9000"),
                Some("198.51.100.39:9000".into()),
            ),
            (Some("::1"), Some(format!("[::1]:{port}"))),
            (Some("orion"), Some(format!("orion:{port}"))),
        ];
        for (arg, addr) in rows {
            assert_eq!(resolve_target(arg.map(str::to_owned)), addr, "arg {arg:?}");
        }
    }
}
