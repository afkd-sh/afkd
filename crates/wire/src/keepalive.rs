//! TCP keepalive for the control wire. An attached client is legitimately silent for long
//! stretches, so the loop clears its read timeout, and a half-open connection (a sleeping
//! laptop, a NAT dropping state) would then leak a server thread per dead client and block
//! the client forever. [`arm_tcp_keepalive`] makes the kernel probe instead, so a vanished
//! peer errors out in about two minutes. TCP only: a UDS peer death is an immediate EOF.

use std::io;
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::time::Duration;

/// Idle time on the connection before the first keepalive probe is sent.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
/// Gap between successive keepalive probes once probing has begun.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Unanswered probes before the connection is declared dead: about 120 s in all.
const KEEPALIVE_COUNT: i32 = 4;

/// Arms TCP keepalive on a control-wire socket. Best-effort at every call site: a failed
/// `setsockopt` degrades to no keepalive, never a refused connection.
///
/// # Errors
///
/// Returns the OS error of the first `setsockopt` that fails.
pub fn arm_tcp_keepalive(stream: &TcpStream) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    set_sockopt(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)?;
    set_sockopt(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPIDLE,
        KEEPALIVE_IDLE.as_secs() as i32,
    )?;
    set_sockopt(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_KEEPINTVL,
        KEEPALIVE_INTERVAL.as_secs() as i32,
    )?;
    set_sockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, KEEPALIVE_COUNT)?;
    Ok(())
}

/// Sets one integer socket option, mapping a failure to the last OS error.
fn set_sockopt(fd: i32, level: i32, name: i32, value: i32) -> io::Result<()> {
    // SAFETY: `fd` is a live socket owned by the caller's `TcpStream`, and `&value` is a valid
    // `i32` for the whole call, as `setsockopt` requires for an integer option.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            (&raw const value).cast::<libc::c_void>(),
            size_of::<i32>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// Reads one integer socket option back off an fd (the `getsockopt` mirror of
    /// [`set_sockopt`]) so a test can assert what `arm_tcp_keepalive` armed.
    fn get_sockopt(fd: i32, level: i32, name: i32) -> i32 {
        let mut value: i32 = -1;
        let mut len = size_of::<i32>() as libc::socklen_t;
        // SAFETY: `fd` is a live socket, and `&mut value`/`&mut len` are valid
        // out-params of the sizes `getsockopt` expects for an integer option.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                level,
                name,
                (&raw mut value).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt failed: {}", io::Error::last_os_error());
        value
    }

    #[test]
    fn arms_keepalive_with_the_intended_budget() {
        // A loopback pair gives a real, connected TCP socket to arm.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();

        arm_tcp_keepalive(&client).expect("keepalive arms on a live loopback socket");

        let fd = client.as_raw_fd();
        assert_eq!(
            get_sockopt(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE),
            1,
            "SO_KEEPALIVE is enabled",
        );
        assert_eq!(
            get_sockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE),
            60,
            "idle before the first probe is 60s",
        );
        assert_eq!(
            get_sockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL),
            15,
            "inter-probe interval is 15s",
        );
        assert_eq!(
            get_sockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT),
            4,
            "probe count before declaring the peer dead is 4",
        );
    }

    #[test]
    fn arming_a_non_socket_fd_is_an_error_not_a_panic() {
        // The best-effort contract the module header promises: every call site treats a
        // failed `setsockopt` as "degrade to no keepalive", so the failure arm must be a
        // returned `io::Error` — never an abort, and never a silent `Ok`. Exercised over
        // the sharpest available non-socket: a regular file's fd, which `setsockopt`
        // rejects with `ENOTSOCK` at the very first option.
        use std::os::fd::{FromRawFd, IntoRawFd};

        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("not-a-socket")).unwrap();
        // SAFETY: `into_raw_fd` consumes the `File`, so the fd has exactly one owner; the
        // `TcpStream` takes that ownership and closes it on drop. It is never used as a
        // real socket — only handed to `setsockopt`, which rejects it.
        let not_a_socket = unsafe { TcpStream::from_raw_fd(file.into_raw_fd()) };

        let err = arm_tcp_keepalive(&not_a_socket).expect_err("a regular file is not a socket");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ENOTSOCK),
            "the fault is the socket-option refusal itself, not an unrelated error: {err}",
        );
    }
}
