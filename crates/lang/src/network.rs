//! A sandbox's `network` entry (§10.1): `name:port`, the one place a sandbox may reach.
//! The name is a host name, `*` for every name, `*.` before a name for every name with one
//! or more labels in front of it, an IP address, or `localhost`, the machine's own
//! loopback. The port is a number, or `*` in `localhost:*` alone.
//!
//! The language owns the grammar because the schema checks every entry; the sandbox meet,
//! the launcher that confines the network and afkd's own `http` calls reuse the parser and
//! the matcher, so one law decides what an entry reaches.

use std::fmt;
use std::net::IpAddr;

use crate::endpoint::{host_name, port_number};

/// The word that names the machine's own loopback in an entry.
const LOCALHOST: &str = "localhost";

/// One entry of a sandbox's `network` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkEntry {
    /// What the entry names.
    pub host: EntryHost,
    /// The port it names.
    pub port: EntryPort,
}

/// The host part of a [`NetworkEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryHost {
    /// `*`: every name, but never the loopback.
    Any,
    /// `*.crates.io`: every name with one or more labels in front of the one held,
    /// lowercase and without the `*.`.
    Suffix(String),
    /// A host name, lowercase and without a trailing dot, reached through the proxy.
    Name(String),
    /// An IP address, reached at exactly that address.
    Address(IpAddr),
    /// `localhost`: the machine's own loopback, by any of its addresses.
    Localhost,
}

/// The port part of a [`NetworkEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryPort {
    /// One port, 1 to 65535.
    Number(u16),
    /// `*`, every port, written only as `localhost:*`.
    Any,
}

/// What a connection is made to, as a [`NetworkEntry`] matches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// A host name, lowercase and without a trailing dot.
    Name(String),
    /// An IP address.
    Address(IpAddr),
}

/// Why a written entry is not one: the problem, and the hint that says how to write it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkEntryError {
    /// What is wrong, as a clause: `the entry has no port`.
    pub problem: String,
    /// How to write it instead, when there is one way: `add one, as "github.com:443"`.
    pub hint: Option<String>,
}

impl NetworkEntryError {
    /// An error with `problem` and `hint`.
    fn new(problem: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            problem: problem.into(),
            hint,
        }
    }
}

impl fmt::Display for NetworkEntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.hint {
            Some(hint) => write!(f, "{}; {hint}", self.problem),
            None => f.write_str(&self.problem),
        }
    }
}

impl std::error::Error for NetworkEntryError {}

/// The entry `text` writes.
///
/// # Errors
///
/// A [`NetworkEntryError`] when `text` is not `name:port`: no port, a port that is not a
/// number or is not 1 to 65535, `*` as the port of anything but `localhost`, the loopback
/// written as an address, or a name that is not a host name.
pub fn parse_network_entry(text: &str) -> Result<NetworkEntry, NetworkEntryError> {
    let (host, port) = split(text)?;
    if host.parse::<IpAddr>().is_ok_and(is_loopback) {
        return Err(NetworkEntryError::new(
            "the loopback is written localhost",
            Some(format!("write \"localhost:{port}\"")),
        ));
    }
    let host = entry_host(host)?;
    let port = entry_port(&host, port)?;
    Ok(NetworkEntry { host, port })
}

/// `text` split at the colon before its port, an IPv6 address's brackets taken off.
fn split(text: &str) -> Result<(&str, &str), NetworkEntryError> {
    if let Some(bracketed) = text.strip_prefix('[') {
        let Some((v6, rest)) = bracketed
            .split_once(']')
            .filter(|(v6, _)| v6.parse::<std::net::Ipv6Addr>().is_ok())
        else {
            return Err(not_a_name());
        };
        return match rest.strip_prefix(':') {
            Some(port) => Ok((v6, port)),
            None => Err(no_port(text)),
        };
    }
    match text.rsplit_once(':') {
        Some((host, _)) if host.contains(':') => Err(NetworkEntryError::new(
            "an IPv6 address is written in brackets",
            Some("write it as \"[2001:db8::1]:443\"".to_owned()),
        )),
        Some((host, port)) => Ok((host, port)),
        None => Err(no_port(text)),
    }
}

/// The fault of an entry written without a port, its hint naming the entry's own host.
fn no_port(text: &str) -> NetworkEntryError {
    NetworkEntryError::new(
        "the entry has no port",
        Some(format!("add one, as \"{}:443\"", hint_host(text))),
    )
}

/// The fault of a host part that is no host.
fn not_a_name() -> NetworkEntryError {
    NetworkEntryError::new(
        "the name is not a host name",
        Some("write a name such as \"github.com:443\"".to_owned()),
    )
}

/// The host a hint writes for an entry that wrote `host`: its own, when it is one, else
/// `github.com`.
fn hint_host(host: &str) -> &str {
    if host.is_empty() || host.contains(char::is_whitespace) || host.contains('[') {
        "github.com"
    } else {
        host
    }
}

/// The host part `host` writes, a loopback address already refused by
/// [`parse_network_entry`].
fn entry_host(host: &str) -> Result<EntryHost, NetworkEntryError> {
    if host
        .strip_suffix('.')
        .unwrap_or(host)
        .eq_ignore_ascii_case(LOCALHOST)
    {
        return Ok(EntryHost::Localhost);
    }
    if host == "*" {
        return Ok(EntryHost::Any);
    }
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(EntryHost::Address(address));
    }
    let (suffix, name) = match host.strip_prefix("*.") {
        Some(name) => (true, name),
        None => (false, host),
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    if host_name(name).is_err() || name.parse::<IpAddr>().is_ok() {
        return Err(not_a_name());
    }
    let name = name.to_ascii_lowercase();
    Ok(if suffix {
        EntryHost::Suffix(name)
    } else {
        EntryHost::Name(name)
    })
}

/// The port part `port` writes for `host`.
fn entry_port(host: &EntryHost, port: &str) -> Result<EntryPort, NetworkEntryError> {
    let example = || match host {
        EntryHost::Name(name) | EntryHost::Suffix(name) => name.clone(),
        EntryHost::Address(address) => written_address(*address),
        EntryHost::Any | EntryHost::Localhost => "github.com".to_owned(),
    };
    if port == "*" {
        return match host {
            EntryHost::Localhost => Ok(EntryPort::Any),
            _ => Err(NetworkEntryError::new(
                "only localhost takes * as its port",
                Some(format!("name the port, as \"{}:443\"", example())),
            )),
        };
    }
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NetworkEntryError::new(
            "the port is not a number",
            Some(format!("write it as a number, as \"{}:443\"", example())),
        ));
    }
    port_number(port)
        .map(EntryPort::Number)
        .map_err(|problem| NetworkEntryError::new(problem, None))
}

/// `address` as an entry writes it, an IPv6 one in brackets.
fn written_address(address: IpAddr) -> String {
    match address {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

/// Whether `address` reaches the machine itself: a loopback address, the unspecified one
/// (a connect to `0.0.0.0` lands on the machine), or either as an IPv4-mapped IPv6 one.
#[must_use]
pub fn is_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
    }
}

impl Destination {
    /// The destination a URL's or a request's host names: an IP address, brackets taken
    /// off an IPv6 one, else a name, lowercased and without a trailing dot.
    #[must_use]
    pub fn of(host: &str) -> Self {
        let bare = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(address) = bare.parse::<IpAddr>() {
            return Self::Address(address);
        }
        let name = bare.strip_suffix('.').unwrap_or(bare);
        Self::Name(name.to_ascii_lowercase())
    }

    /// Whether the destination is the machine's own loopback: `localhost` or a `.localhost`
    /// name, which is the loopback by definition (RFC 6761), or an address [`is_loopback`]
    /// holds.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        match self {
            Self::Name(name) => {
                name == LOCALHOST
                    || name
                        .strip_suffix(LOCALHOST)
                        .is_some_and(|front| front.ends_with('.'))
            }
            Self::Address(address) => is_loopback(*address),
        }
    }
}

impl NetworkEntry {
    /// Whether this entry lets a connection reach `destination` at `port`. A name matches
    /// the name it writes, `*.x` a name ending in `.x` and an address that address. `*`
    /// matches every other destination, but never the loopback: the loopback is reached only
    /// by a `localhost` entry, or by an entry that writes the `.localhost` name it is asked
    /// for, and a `localhost` entry reaches nothing else.
    #[must_use]
    pub fn allows(&self, destination: &Destination, port: u16) -> bool {
        let port_matches = match self.port {
            EntryPort::Number(own) => own == port,
            EntryPort::Any => true,
        };
        if !port_matches {
            return false;
        }
        match (&self.host, destination) {
            (EntryHost::Localhost, _) => destination.is_loopback(),
            (EntryHost::Any, _) => !destination.is_loopback(),
            (EntryHost::Suffix(suffix), Destination::Name(name)) => name
                .strip_suffix(suffix.as_str())
                .and_then(|front| front.strip_suffix('.'))
                .is_some_and(|front| !front.is_empty()),
            (EntryHost::Name(own), Destination::Name(name)) => own == name,
            (EntryHost::Address(own), Destination::Address(address)) => own == address,
            _ => false,
        }
    }
}

impl fmt::Display for NetworkEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            EntryHost::Any => f.write_str("*")?,
            EntryHost::Suffix(name) => write!(f, "*.{name}")?,
            EntryHost::Name(name) => f.write_str(name)?,
            EntryHost::Address(address) => f.write_str(&written_address(*address))?,
            EntryHost::Localhost => f.write_str(LOCALHOST)?,
        }
        match self.port {
            EntryPort::Number(port) => write!(f, ":{port}"),
            EntryPort::Any => f.write_str(":*"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> NetworkEntry {
        parse_network_entry(text).unwrap_or_else(|err| panic!("{text}: {err}"))
    }

    #[test]
    fn every_form_of_an_entry_parses_and_prints_as_written() {
        for (written, host, port) in [
            (
                "github.com:443",
                EntryHost::Name("github.com".into()),
                EntryPort::Number(443),
            ),
            (
                "GitHub.COM.:22",
                EntryHost::Name("github.com".into()),
                EntryPort::Number(22),
            ),
            (
                "*.crates.io:443",
                EntryHost::Suffix("crates.io".into()),
                EntryPort::Number(443),
            ),
            ("*:80", EntryHost::Any, EntryPort::Number(80)),
            (
                "localhost:5432",
                EntryHost::Localhost,
                EntryPort::Number(5432),
            ),
            ("LocalHost.:*", EntryHost::Localhost, EntryPort::Any),
            (
                "192.0.2.10:22",
                EntryHost::Address("192.0.2.10".parse().unwrap()),
                EntryPort::Number(22),
            ),
            (
                "[2001:db8::1]:443",
                EntryHost::Address("2001:db8::1".parse().unwrap()),
                EntryPort::Number(443),
            ),
            (
                "a:65535",
                EntryHost::Name("a".into()),
                EntryPort::Number(65535),
            ),
        ] {
            let parsed = entry(written);
            assert_eq!(parsed, NetworkEntry { host, port }, "{written}");
            assert_eq!(
                parse_network_entry(&parsed.to_string()),
                Ok(parsed.clone()),
                "{written} prints as {parsed}, which reads back the same"
            );
        }
    }

    #[test]
    fn an_entry_that_is_not_one_says_why_and_how_to_write_it() {
        let name = (
            "the name is not a host name",
            Some("write a name such as \"github.com:443\""),
        );
        for (written, problem, hint) in [
            (
                "github.com",
                "the entry has no port",
                Some("add one, as \"github.com:443\""),
            ),
            (
                "",
                "the entry has no port",
                Some("add one, as \"github.com:443\""),
            ),
            (
                "[::1]",
                "the entry has no port",
                Some("add one, as \"github.com:443\""),
            ),
            (
                "github.com:https",
                "the port is not a number",
                Some("write it as a number, as \"github.com:443\""),
            ),
            (
                "github.com:",
                "the port is not a number",
                Some("write it as a number, as \"github.com:443\""),
            ),
            (
                "github.com:*",
                "only localhost takes * as its port",
                Some("name the port, as \"github.com:443\""),
            ),
            (
                "*.crates.io:*",
                "only localhost takes * as its port",
                Some("name the port, as \"crates.io:443\""),
            ),
            (
                "127.0.0.1:5432",
                "the loopback is written localhost",
                Some("write \"localhost:5432\""),
            ),
            (
                "[::1]:5432",
                "the loopback is written localhost",
                Some("write \"localhost:5432\""),
            ),
            (
                "0.0.0.0:80",
                "the loopback is written localhost",
                Some("write \"localhost:80\""),
            ),
            (
                "[::ffff:127.0.0.1]:*",
                "the loopback is written localhost",
                Some("write \"localhost:*\""),
            ),
            ("x:0", "the port must be 1 to 65535", None),
            ("x:65536", "the port must be 1 to 65535", None),
            (":443", name.0, name.1),
            ("*.:443", name.0, name.1),
            ("a..b:443", name.0, name.1),
            ("git hub.com:443", name.0, name.1),
            ("*github.com:443", name.0, name.1),
            ("api.*.com:443", name.0, name.1),
            ("[nope]:443", name.0, name.1),
            (
                "2001:db8::1:443",
                "an IPv6 address is written in brackets",
                Some("write it as \"[2001:db8::1]:443\""),
            ),
        ] {
            let want = NetworkEntryError::new(problem, hint.map(str::to_owned));
            assert_eq!(parse_network_entry(written), Err(want), "{written}");
        }
    }

    #[test]
    fn the_loopback_is_reached_by_a_localhost_entry_and_nothing_else() {
        let local = [
            Destination::of("localhost"),
            Destination::of("LOCALHOST."),
            Destination::of("127.0.0.1"),
            Destination::of("127.8.9.10"),
            Destination::of("[::1]"),
            Destination::of("0.0.0.0"),
            Destination::of("::ffff:127.0.0.1"),
        ];
        for destination in &local {
            assert!(
                entry("localhost:5432").allows(destination, 5432),
                "{destination:?}"
            );
            assert!(
                entry("localhost:*").allows(destination, 1),
                "{destination:?}"
            );
            assert!(
                !entry("localhost:5432").allows(destination, 5433),
                "{destination:?}"
            );
            for other in ["*:5432", "*.localhost:5432", "localhost.:5432x"] {
                if let Ok(other) = parse_network_entry(other) {
                    assert!(!other.allows(destination, 5432), "{other} {destination:?}");
                }
            }
        }
        let away = Destination::of("github.com");
        assert!(!entry("localhost:*").allows(&away, 443));
    }

    #[test]
    fn names_suffixes_and_addresses_match_only_what_they_write() {
        let crates = entry("*.crates.io:443");
        assert!(crates.allows(&Destination::of("index.crates.io"), 443));
        assert!(crates.allows(&Destination::of("a.b.Crates.IO."), 443));
        assert!(!crates.allows(&Destination::of("crates.io"), 443));
        assert!(!crates.allows(&Destination::of("evilcrates.io"), 443));
        assert!(!crates.allows(&Destination::of("index.crates.io"), 80));

        let forge = entry("forge.example:22");
        assert!(forge.allows(&Destination::of("Forge.Example"), 22));
        assert!(!forge.allows(&Destination::of("api.forge.example"), 22));
        assert!(!forge.allows(&Destination::of("192.0.2.4"), 22));

        let any = entry("*:443");
        assert!(any.allows(&Destination::of("example.org"), 443));
        assert!(any.allows(&Destination::of("192.0.2.4"), 443));
        assert!(!any.allows(&Destination::of("example.org"), 444));
        // `*` never reaches the loopback, by an address or by a `.localhost` name.
        for local in [
            "localhost",
            "127.0.0.1",
            "[::1]",
            "x.localhost",
            "a.b.Localhost.",
        ] {
            assert!(!any.allows(&Destination::of(local), 443), "{local}");
        }
        // A `.localhost` name is reached by an entry that writes it, or by `localhost`.
        assert!(entry("svc.localhost:8080").allows(&Destination::of("svc.localhost"), 8080));
        assert!(!entry("svc.localhost:8080").allows(&Destination::of("other.localhost"), 8080));
        assert!(entry("*.localhost:8080").allows(&Destination::of("api.localhost"), 8080));
        assert!(entry("localhost:8080").allows(&Destination::of("api.localhost"), 8080));
        assert!(!entry("*.example:8080").allows(&Destination::of("api.localhost"), 8080));

        let lan = entry("192.0.2.10:22");
        assert!(lan.allows(&Destination::of("192.0.2.10"), 22));
        assert!(!lan.allows(&Destination::of("192.0.2.11"), 22));
        assert!(!lan.allows(&Destination::of("box.example"), 22));
        let v6 = entry("[2001:db8::1]:443");
        assert!(v6.allows(&Destination::of("[2001:db8::1]"), 443));
        assert!(v6.allows(&Destination::of("2001:db8:0::1"), 443));
    }
}
