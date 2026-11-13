//! What the supervisor does with a `connect`, `bind` or `listen` a confined process makes
//! (ADR-0084 §4): pure, so every row of the law is a unit test. A connection reaches the
//! loopback only by a `localhost` entry or the sandbox's own proxy, and an address only by
//! an entry that writes it, `*` included; a name is the proxy's. A bind takes a listed
//! `localhost` port on the loopback alone, and a `listen` needs a bind before it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use afkd_sandbox::{Destination, Network};

/// The address a `connect` or `bind` names, read from the `sockaddr` the process passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Address {
    /// An IPv4 or IPv6 address and port.
    Inet(SocketAddr),
    /// A Unix socket at this path, as the process wrote it, without its trailing NULs.
    UnixPath(Vec<u8>),
    /// A Unix socket in the abstract namespace, which is the machine's, not the sandbox's.
    UnixAbstract,
    /// A Unix address with no path: an autobind.
    UnixUnnamed,
    /// A netlink address: the local kernel.
    Netlink,
    /// `AF_UNSPEC`, which dissolves a connection.
    Unspec,
    /// Any other family.
    Other,
}

/// What a `connect` or `bind` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Call {
    /// `connect`.
    Connect,
    /// `bind`.
    Bind,
}

/// What the supervisor does with a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Make the call for the process, with the address as read.
    Perform,
    /// Fail it with this errno, and say what was refused, and why, on the step's stderr when
    /// there is something to say.
    Refuse(i32, Option<String>),
}

/// Reads the `sockaddr` in `bytes`, as long as the process said it was.
///
/// # Errors
///
/// `EINVAL` for an address shorter than its family's, as the kernel answers one.
pub(crate) fn read_address(bytes: &[u8]) -> Result<Address, i32> {
    let Some(family) = bytes.get(..2) else {
        return Err(libc::EINVAL);
    };
    let family = libc::sa_family_t::from_ne_bytes([family[0], family[1]]);
    let port = || u16::from_be_bytes([bytes[2], bytes[3]]);
    Ok(match i32::from(family) {
        libc::AF_INET if bytes.len() >= 16 => {
            let ip = Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]);
            Address::Inet(SocketAddr::new(IpAddr::V4(ip), port()))
        }
        // 24 is RFC 2133's length, without the scope id, which the kernel takes too.
        libc::AF_INET6 if bytes.len() >= 24 => {
            let mut octets = [0; 16];
            octets.copy_from_slice(&bytes[8..24]);
            Address::Inet(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port()))
        }
        libc::AF_INET | libc::AF_INET6 => return Err(libc::EINVAL),
        libc::AF_UNIX => match &bytes[2..] {
            [] => Address::UnixUnnamed,
            [0, ..] => Address::UnixAbstract,
            path => {
                let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
                Address::UnixPath(path[..end].to_vec())
            }
        },
        libc::AF_NETLINK => Address::Netlink,
        libc::AF_UNSPEC => Address::Unspec,
        _ => Address::Other,
    })
}

/// What to do with `call` to `address`, from a process whose sandbox reaches `network`
/// through its proxy at `127.0.0.1:proxy_port`.
pub(crate) fn decide(call: Call, address: &Address, network: &Network, proxy_port: u16) -> Verdict {
    match (call, address) {
        (Call::Connect, Address::Inet(to)) => connect_to(*to, network, proxy_port),
        (Call::Bind, Address::Inet(at)) => bind_at(*at, network),
        // A path is resolved in the process's own root, so it reaches only what its sandbox
        // binds; the abstract namespace is the machine's.
        (Call::Connect, Address::UnixAbstract) => Verdict::Refuse(
            libc::EACCES,
            Some("an abstract Unix socket, which is the machine's".to_owned()),
        ),
        (_, Address::Other) => Verdict::Refuse(libc::EAFNOSUPPORT, None),
        _ => Verdict::Perform,
    }
}

/// What to do with a `listen` on a socket bound at `local`, `None` for one that is not a
/// TCP socket. An unbound one would bind every address.
pub(crate) fn decide_listen(local: Option<SocketAddr>) -> Verdict {
    match local {
        Some(local) if local.port() == 0 => Verdict::Refuse(
            libc::EACCES,
            Some(
                "a listen on a socket bound to no port, which would take every address".to_owned(),
            ),
        ),
        _ => Verdict::Perform,
    }
}

/// A `connect` to `to`.
fn connect_to(to: SocketAddr, network: &Network, proxy_port: u16) -> Verdict {
    let ip = to.ip().to_canonical();
    let own_proxy = ip == IpAddr::V4(Ipv4Addr::LOCALHOST) && to.port() == proxy_port;
    if own_proxy || network.allows(&Destination::Address(ip), to.port()) {
        Verdict::Perform
    } else {
        Verdict::Refuse(libc::EACCES, Some(unlisted(&endpoint(ip, to.port()))))
    }
}

/// A `bind` at `at`: the loopback only, never every address, at a port a `localhost` entry
/// names.
fn bind_at(at: SocketAddr, network: &Network) -> Verdict {
    let ip = at.ip().to_canonical();
    if ip.is_loopback() && network.allows(&Destination::Address(ip), at.port()) {
        Verdict::Perform
    } else {
        let what = format!("a bind at {}", endpoint(ip, at.port()));
        Verdict::Refuse(libc::EACCES, Some(unlisted(&what)))
    }
}

/// `what`, which the network list does not name.
fn unlisted(what: &str) -> String {
    format!("{what}, which its network list does not name")
}

/// `ip:port` as an entry writes it, an IPv6 address in brackets.
fn endpoint(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_sandbox::parse_network_entry;

    fn network(lists: &[&[&str]]) -> Network {
        Network::of(
            lists
                .iter()
                .map(|list| {
                    list.iter()
                        .map(|e| parse_network_entry(e).unwrap())
                        .collect()
                })
                .collect(),
        )
    }

    fn inet(text: &str) -> Address {
        Address::Inet(text.parse().unwrap())
    }

    const PROXY: u16 = 41_000;

    #[test]
    fn a_connect_reaches_the_loopback_by_localhost_and_an_address_by_its_entry() {
        let listed = network(&[&["localhost:5432", "github.com:22", "192.0.2.10:22", "*:8443"]]);
        // (to, performed).
        for (to, performed) in [
            ("127.0.0.1:5432", true),
            ("[::1]:5432", true),
            ("[::ffff:127.0.0.1]:5432", true),
            ("127.0.0.2:5432", true),
            ("127.0.0.1:5433", false),
            ("0.0.0.0:5432", true),
            // The proxy is the sandbox's own, on 127.0.0.1 alone.
            ("127.0.0.1:41000", true),
            ("[::1]:41000", false),
            // A name's port, at an address, is not the name.
            ("140.82.121.4:22", false),
            ("192.0.2.10:22", true),
            ("[::ffff:192.0.2.10]:22", true),
            ("192.0.2.11:22", false),
            ("192.0.2.1:8443", true),
            ("192.0.2.1:5432", false),
            ("127.0.0.1:8443", false),
        ] {
            let verdict = decide(Call::Connect, &inet(to), &listed, PROXY);
            assert_eq!(verdict == Verdict::Perform, performed, "{to}: {verdict:?}");
        }
        assert_eq!(
            decide(Call::Connect, &inet("140.82.121.4:22"), &listed, PROXY),
            Verdict::Refuse(
                libc::EACCES,
                Some("140.82.121.4:22, which its network list does not name".to_owned())
            )
        );
    }

    #[test]
    fn a_bind_takes_a_listed_localhost_port_on_the_loopback_alone() {
        let one = network(&[&["localhost:8080", "*:443"]]);
        let any = network(&[&["localhost:*"]]);
        for (at, on_one, on_any) in [
            ("127.0.0.1:8080", true, true),
            ("[::1]:8080", true, true),
            ("127.0.0.1:8081", false, true),
            ("127.0.0.1:0", false, true),
            ("0.0.0.0:8080", false, false),
            ("[::]:8080", false, false),
            ("192.0.2.10:8080", false, false),
            ("127.0.0.1:443", false, true),
        ] {
            assert_eq!(
                decide(Call::Bind, &inet(at), &one, PROXY) == Verdict::Perform,
                on_one,
                "{at} under localhost:8080"
            );
            assert_eq!(
                decide(Call::Bind, &inet(at), &any, PROXY) == Verdict::Perform,
                on_any,
                "{at} under localhost:*"
            );
        }
    }

    #[test]
    fn every_list_must_name_a_connection() {
        let nested = network(&[&["localhost:*"], &["localhost:5432"]]);
        assert_eq!(
            decide(Call::Connect, &inet("127.0.0.1:5432"), &nested, PROXY),
            Verdict::Perform
        );
        assert!(matches!(
            decide(Call::Connect, &inet("127.0.0.1:8080"), &nested, PROXY),
            Verdict::Refuse(libc::EACCES, _)
        ));
    }

    #[test]
    fn local_families_are_performed_and_the_abstract_namespace_refused() {
        let listed = network(&[&["localhost:5432"]]);
        for address in [
            Address::UnixPath(b"/run/postgresql/.s.PGSQL.5432".to_vec()),
            Address::UnixPath("relativ/ソケット".as_bytes().to_vec()),
            Address::UnixUnnamed,
            Address::Netlink,
            Address::Unspec,
        ] {
            for call in [Call::Connect, Call::Bind] {
                assert_eq!(
                    decide(call, &address, &listed, PROXY),
                    Verdict::Perform,
                    "{address:?}"
                );
            }
        }
        assert!(matches!(
            decide(Call::Connect, &Address::UnixAbstract, &listed, PROXY),
            Verdict::Refuse(libc::EACCES, Some(_))
        ));
        assert_eq!(
            decide(Call::Bind, &Address::UnixAbstract, &listed, PROXY),
            Verdict::Perform
        );
        assert_eq!(
            decide(Call::Connect, &Address::Other, &listed, PROXY),
            Verdict::Refuse(libc::EAFNOSUPPORT, None)
        );
    }

    #[test]
    fn a_listen_needs_a_port_bound_first() {
        assert_eq!(
            decide_listen(Some("127.0.0.1:8080".parse().unwrap())),
            Verdict::Perform
        );
        assert_eq!(decide_listen(None), Verdict::Perform);
        assert!(matches!(
            decide_listen(Some("0.0.0.0:0".parse().unwrap())),
            Verdict::Refuse(libc::EACCES, Some(_))
        ));
    }

    #[test]
    fn a_sockaddr_reads_as_its_family_writes_it() {
        let v4 = {
            let mut b = vec![0u8; 16];
            b[..2].copy_from_slice(&(libc::AF_INET as libc::sa_family_t).to_ne_bytes());
            b[2..4].copy_from_slice(&5432u16.to_be_bytes());
            b[4..8].copy_from_slice(&[127, 0, 0, 1]);
            b
        };
        assert_eq!(read_address(&v4), Ok(inet("127.0.0.1:5432")));
        assert_eq!(read_address(&v4[..15]), Err(libc::EINVAL));
        let v6 = {
            let mut b = vec![0u8; 28];
            b[..2].copy_from_slice(&(libc::AF_INET6 as libc::sa_family_t).to_ne_bytes());
            b[2..4].copy_from_slice(&443u16.to_be_bytes());
            b[8..24].copy_from_slice(&"2001:db8::1".parse::<Ipv6Addr>().unwrap().octets());
            b
        };
        assert_eq!(read_address(&v6), Ok(inet("[2001:db8::1]:443")));
        assert_eq!(read_address(&v6[..24]), Ok(inet("[2001:db8::1]:443")));
        let unix = |path: &[u8]| {
            let mut b = (libc::AF_UNIX as libc::sa_family_t).to_ne_bytes().to_vec();
            b.extend_from_slice(path);
            b
        };
        assert_eq!(
            read_address(&unix(b"/tmp/s\0\0\0")),
            Ok(Address::UnixPath(b"/tmp/s".to_vec()))
        );
        assert_eq!(read_address(&unix(b"\0afkd")), Ok(Address::UnixAbstract));
        assert_eq!(read_address(&unix(b"")), Ok(Address::UnixUnnamed));
        assert_eq!(read_address(&[0]), Err(libc::EINVAL));
    }
}
