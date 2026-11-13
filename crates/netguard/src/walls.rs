//! The kernel's walls around a sandbox (ADR-0084 §3): Landlock's TCP port rules and its
//! abstract-Unix-socket scope, and the seccomp filter of [`crate::filter`]. Built in the
//! launcher, raised in the child just before it execs `bwrap`, so they hold for the whole
//! confined tree and never for afkd's own supervisor and proxy.
//!
//! Landlock is reached through its three syscalls directly: the `landlock` crate's
//! compatibility layer would only stand between afkd and the one ABI it requires.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use afkd_sandbox::{EntryHost, EntryPort, Network};

use crate::filter::{self, Mode};

/// The Landlock ABI a sandbox needs: 4 brought TCP port rules, 6 the abstract-Unix scope.
const LANDLOCK_ABI: i64 = 6;
/// `landlock_create_ruleset`'s flag that asks for the ABI version.
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
/// A network port rule.
const LANDLOCK_RULE_NET_PORT: libc::c_int = 2;
/// Binding a TCP socket to a port.
const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1;
/// Connecting a TCP socket to a port.
const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 2;
/// No connecting to an abstract Unix socket made outside the domain.
const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;

/// `struct landlock_ruleset_attr` as of ABI 6.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `struct landlock_net_port_attr`, packed as the kernel declares it.
#[repr(C, packed)]
struct NetPortAttr {
    allowed_access: u64,
    port: u64,
}

/// Why a sandbox cannot be raised on this kernel, said once before anything runs.
///
/// # Errors
///
/// What is missing: Landlock below ABI 6, and under a list, a pidfd for one thread or
/// seccomp's notifications.
pub fn check_floor(listed: bool) -> Result<(), String> {
    // SAFETY: with a null attribute, a size of 0 and the version flag the syscall only
    // answers the ABI it supports, or an errno.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < LANDLOCK_ABI {
        let has = if abi < 0 {
            format!("no Landlock ({})", io::Error::last_os_error())
        } else {
            format!("Landlock ABI {abi}")
        };
        return Err(format!(
            "this kernel has {has}, and a sandbox needs Landlock ABI {LANDLOCK_ABI} (Linux 6.12)"
        ));
    }
    if !listed {
        return Ok(());
    }
    // SAFETY: `pidfd_open` of this process with `PIDFD_THREAD` makes a new fd or fails; the
    // fd is owned at once.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), libc::PIDFD_THREAD) };
    if pidfd < 0 {
        return Err(format!(
            "this kernel cannot open a pidfd for one thread ({}), which a sandbox with a \
             network list needs (Linux 6.9)",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: the syscall returned a new fd this function owns alone.
    drop(unsafe { OwnedFd::from_raw_fd(pidfd as RawFd) });
    let mut sizes = libc::seccomp_notif_sizes {
        seccomp_notif: 0,
        seccomp_notif_resp: 0,
        seccomp_data: 0,
    };
    // SAFETY: `SECCOMP_GET_NOTIF_SIZES` writes the three sizes into the struct it is given.
    let asked = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_NOTIF_SIZES,
            0,
            &raw mut sizes,
        )
    };
    if asked < 0 {
        return Err(format!(
            "this kernel has no seccomp notifications ({}), which a sandbox with a network \
             list needs",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// The walls of one sandbox, built before its child is made so raising them allocates
/// nothing.
#[derive(Debug)]
pub(crate) struct Walls {
    /// The Landlock ruleset, its rules added.
    ruleset: OwnedFd,
    /// The seccomp program.
    filter: Vec<libc::sock_filter>,
    /// Whether the filter hands calls to a supervisor, so raising it makes a listener.
    listed: bool,
}

impl Walls {
    /// The walls of a sandbox reaching `network`, whose proxy, when it has a list, is on
    /// `proxy_port`.
    ///
    /// # Errors
    ///
    /// The errno of a Landlock syscall that failed.
    pub(crate) fn new(network: &Network, proxy_port: Option<u16>) -> io::Result<Self> {
        let listed = !network.reaches_nothing();
        let ports = if listed {
            port_rules(network, proxy_port)
        } else {
            Some((Vec::new(), Vec::new()))
        };
        let attr = RulesetAttr {
            handled_access_fs: 0,
            handled_access_net: if ports.is_some() {
                LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP
            } else {
                0
            },
            scoped: LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET,
        };
        // SAFETY: the attribute is a live `RulesetAttr` of the size given; the syscall makes
        // a new fd or fails.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the syscall returned a new fd, owned from here on.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        if let Some((connect, bind)) = ports {
            for (ports, access) in [
                (connect, LANDLOCK_ACCESS_NET_CONNECT_TCP),
                (bind, LANDLOCK_ACCESS_NET_BIND_TCP),
            ] {
                for port in ports {
                    add_port_rule(&ruleset, access, port)?;
                }
            }
        }
        let mode = if listed { Mode::Listed } else { Mode::Nothing };
        Ok(Self {
            ruleset,
            filter: filter::program(mode),
            listed,
        })
    }

    /// Raises the walls on the calling process and everything it will start: no new
    /// privileges, the Landlock domain, then the filter. Returns the filter's listener under a
    /// list, which the caller hands to the supervisor.
    ///
    /// Async-signal-safe, for a child between `fork` and `exec`: syscalls only, on data
    /// built before.
    ///
    /// # Errors
    ///
    /// The errno of the syscall that failed; `EBUSY` from the filter means the process
    /// already runs under another listener, a sandbox with a list around this one.
    pub(crate) fn raise(&self) -> io::Result<Option<RawFd>> {
        // SAFETY: `prctl` with these arguments only sets the flag.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the ruleset fd is live for `self`'s lifetime.
        let restricted = unsafe {
            libc::syscall(
                libc::SYS_landlock_restrict_self,
                self.ruleset.as_raw_fd(),
                0u32,
            )
        };
        if restricted != 0 {
            return Err(io::Error::last_os_error());
        }
        let program = libc::sock_fprog {
            len: u16::try_from(self.filter.len()).unwrap_or(u16::MAX),
            filter: self.filter.as_ptr().cast_mut(),
        };
        let flags = if self.listed {
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV
        } else {
            0
        };
        // SAFETY: the program points at `self.filter`, alive for the call, and its length is
        // the vector's; with `NEW_LISTENER` the syscall returns a new fd.
        let installed = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                flags,
                &raw const program,
            )
        };
        if installed < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(self.listed.then_some(installed as RawFd))
    }
}

/// Adds the rule that allows `access` on `port` to `ruleset`.
fn add_port_rule(ruleset: &OwnedFd, access: u64, port: u16) -> io::Result<()> {
    let attr = NetPortAttr {
        allowed_access: access,
        port: u64::from(port),
    };
    // SAFETY: the attribute is a live `NetPortAttr`, the type `LANDLOCK_RULE_NET_PORT` reads.
    let added = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_NET_PORT,
            &raw const attr,
            0u32,
        )
    };
    if added != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The TCP ports Landlock lets a confined process connect to and bind, a wall under the
/// supervisor's exact check, so a superset of what it allows: the proxy's port, every port
/// an address or a `localhost` entry names, and every `localhost` port for a bind. `None`
/// when some entry takes every port, which Landlock cannot write.
fn port_rules(network: &Network, proxy_port: Option<u16>) -> Option<(Vec<u16>, Vec<u16>)> {
    let mut connect: Vec<u16> = proxy_port.into_iter().collect();
    let mut bind = Vec::new();
    for entry in network.lists.iter().flatten() {
        let EntryPort::Number(port) = entry.port else {
            return None;
        };
        match entry.host {
            EntryHost::Localhost => {
                connect.push(port);
                bind.push(port);
            }
            EntryHost::Address(_) | EntryHost::Any => connect.push(port),
            EntryHost::Name(_) | EntryHost::Suffix(_) => {}
        }
    }
    connect.sort_unstable();
    connect.dedup();
    bind.sort_unstable();
    bind.dedup();
    Some((connect, bind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_sandbox::parse_network_entry;

    fn network(entries: &[&str]) -> Network {
        Network::of(vec![entries
            .iter()
            .map(|e| parse_network_entry(e).unwrap())
            .collect()])
    }

    #[test]
    fn landlock_gets_every_port_the_supervisor_may_allow() {
        let listed = network(&[
            "api.anthropic.com:443",
            "*.crates.io:443",
            "localhost:5432",
            "192.0.2.10:22",
            "*:8443",
        ]);
        assert_eq!(
            port_rules(&listed, Some(41_000)),
            Some((vec![22, 5432, 8443, 41_000], vec![5432]))
        );
        assert_eq!(port_rules(&network(&["localhost:*"]), Some(41_000)), None);
    }
}
