//! The endpoint `afkd.connect` names a daemon by (reference §14.7), read as the CLI reads an
//! `@host[:port]` target: `host`, `host:port` or `[v6]:port`, the port [`DEFAULT_PORT`]
//! unless written. The checker refuses a literal that is not one at load, and the interpreter
//! a computed one when the call that dials it runs.

use std::net::{IpAddr, Ipv6Addr};

/// The port a daemon's TCP endpoint listens on and is dialled at when its address writes
/// none.
pub const DEFAULT_PORT: u16 = 8788;

/// The longest DNS name, in bytes (RFC 1035 §2.3.4).
const MAX_NAME: usize = 253;

/// The longest label of a DNS name, in bytes (RFC 1035 §2.3.4).
const MAX_LABEL: usize = 63;

/// The `host:port` a daemon call dials for the endpoint `text`: `text` itself when it writes
/// a port, else `text` with [`DEFAULT_PORT`], an IPv6 address bracketed. The host is an IPv4
/// or IPv6 address or a DNS name of ASCII letters, digits and hyphens.
///
/// # Errors
///
/// Why `text` is not a `host[:port]`, as a clause: `the port must be 1 to 65535`.
pub fn daemon_endpoint(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("it is empty".to_owned());
    }
    if text.contains("://") {
        return Err("it is a host and a port, with no scheme before them".to_owned());
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(match ip {
            IpAddr::V4(ip) => format!("{ip}:{DEFAULT_PORT}"),
            IpAddr::V6(ip) => format!("[{ip}]:{DEFAULT_PORT}"),
        });
    }
    if let Some(bracketed) = text.strip_prefix('[') {
        let Some((v6, rest)) = bracketed.split_once(']') else {
            return Err("its \"[\" is never closed".to_owned());
        };
        if v6.parse::<Ipv6Addr>().is_err() {
            return Err("its brackets hold no IPv6 address".to_owned());
        }
        return match rest.strip_prefix(':') {
            Some(port) => port_number(port).map(|_| text.to_owned()),
            None if rest.is_empty() => {
                Err("an IPv6 address in brackets takes a port after them".to_owned())
            }
            None => Err("an IPv6 address in brackets takes only a port after them".to_owned()),
        };
    }
    let Some((host, port)) = text.rsplit_once(':') else {
        host_name(text)?;
        return Ok(format!("{text}:{DEFAULT_PORT}"));
    };
    if host.is_empty() {
        return Err("it has no host before the port".to_owned());
    }
    host_name(host)?;
    port_number(port)?;
    Ok(text.to_owned())
}

/// `port` as a port number, 1 to 65535 in decimal digits.
pub(crate) fn port_number(port: &str) -> Result<u16, String> {
    if port.is_empty() {
        return Err("it has no port after the colon".to_owned());
    }
    port.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| port.parse::<u16>().ok())
        .flatten()
        .filter(|&port| port != 0)
        .ok_or_else(|| "the port must be 1 to 65535".to_owned())
}

/// Checks that `host` is a DNS name an IP address did not already read: labels of ASCII
/// letters, digits and hyphens, each 1 to 63 bytes, none opening or closing with a hyphen,
/// joined by single dots, at most 253 bytes in all.
pub(crate) fn host_name(host: &str) -> Result<(), String> {
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return Err("a host name holds only ASCII letters, digits, hyphens and dots".to_owned());
    }
    if host.len() > MAX_NAME {
        return Err(format!("a host name is at most {MAX_NAME} characters"));
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > MAX_LABEL {
            return Err(format!(
                "a host name's labels are 1 to {MAX_LABEL} characters, between single dots"
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("a host name's labels neither start nor end with a hyphen".to_owned());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_without_a_port_dials_the_default_one() {
        for (written, dialled) in [
            ("orion", "orion:8788"),
            ("build-box.lan", "build-box.lan:8788"),
            ("localhost", "localhost:8788"),
            ("198.51.100.39", "198.51.100.39:8788"),
            ("::1", "[::1]:8788"),
            ("2001:0db8::1", "[2001:db8::1]:8788"),
            // An unbracketed IPv6 address that ends in digits is an address, not a port.
            ("::1:9000", "[::1:9000]:8788"),
            ("orion:9000", "orion:9000"),
            ("orion:08788", "orion:08788"),
            ("127.0.0.1:1", "127.0.0.1:1"),
            ("[2001:db8::1]:65535", "[2001:db8::1]:65535"),
            ("[::]:8788", "[::]:8788"),
        ] {
            assert_eq!(
                daemon_endpoint(written).as_deref(),
                Ok(dialled),
                "{written}"
            );
        }
        let longest = vec!["a".repeat(MAX_LABEL); 4].join(".")[..MAX_NAME].to_owned();
        assert_eq!(daemon_endpoint(&longest), Ok(format!("{longest}:8788")));
    }

    #[test]
    fn an_endpoint_that_is_not_a_host_and_port_says_why() {
        let labels = "a host name's labels are 1 to 63 characters, between single dots";
        let chars = "a host name holds only ASCII letters, digits, hyphens and dots";
        let port = "the port must be 1 to 65535";
        for (written, why) in [
            ("", "it is empty"),
            (" ", chars),
            ("orion ", chars),
            ("me@orion", chars),
            ("orion/x", chars),
            ("東京:8788", chars),
            ("ウェブ", chars),
            (
                "http://orion",
                "it is a host and a port, with no scheme before them",
            ),
            ("orion:", "it has no port after the colon"),
            (":8788", "it has no host before the port"),
            ("orion:0", port),
            ("orion:65536", port),
            ("orion:http", port),
            ("orion:+80", port),
            ("orion:-1", port),
            ("a..b", labels),
            (".orion", labels),
            ("orion.", labels),
            (
                "-orion",
                "a host name's labels neither start nor end with a hyphen",
            ),
            (
                "orion-.lan",
                "a host name's labels neither start nor end with a hyphen",
            ),
            (
                "[::1]",
                "an IPv6 address in brackets takes a port after them",
            ),
            (
                "[::1]8788",
                "an IPv6 address in brackets takes only a port after them",
            ),
            ("[::1:8788", "its \"[\" is never closed"),
            ("[orion]:8788", "its brackets hold no IPv6 address"),
            ("[::1]:0", port),
            ("a:b:8788", chars),
        ] {
            assert_eq!(daemon_endpoint(written), Err(why.to_owned()), "{written:?}");
        }
        let long_label = format!("{}.lan", "a".repeat(MAX_LABEL + 1));
        assert_eq!(daemon_endpoint(&long_label), Err(labels.to_owned()));
        let long_name = vec!["a".repeat(MAX_LABEL); 4].join(".");
        assert_eq!(
            daemon_endpoint(&long_name),
            Err("a host name is at most 253 characters".to_owned())
        );
    }
}
