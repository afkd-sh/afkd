//! `afkd sandbox-net`, the launcher a sandbox starts through (ADR-0084 §2). The confiner puts
//! it in front of `bwrap`: `afkd sandbox-net <network> -- bwrap … -- <program>`.
//!
//! - With a network that reaches nothing it raises the walls on itself and execs the rest, so
//!   no process of afkd's stays behind.
//! - With a list it binds the sandbox's proxy, starts the rest as its child with the walls
//!   raised between `fork` and `exec`, takes the filter's listener back from it, and serves
//!   the proxy and the supervisor until the child ends, ending as it did. It is outside every
//!   namespace the child makes, so nothing confined can see it.

use std::io;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::thread;

use afkd_sandbox::{Network, NET_CONNECTOR};

use crate::admit::Admitted;
use crate::proxy::{system_resolve, Proxy};
use crate::supervise::Supervisor;
use crate::walls::{check_floor, Walls};

/// The exit code of a launch that could not start its program, as `env` and `timeout` use.
const CANNOT_START: i32 = 125;

/// The variable a confined `afkd sandbox-connect` reads the proxy from.
pub(crate) const PROXY_VARIABLE: &str = "AFKD_SANDBOX_PROXY";

/// What `NO_PROXY` holds, so a client reaches the loopback directly, as a `localhost` entry
/// lets it.
const NO_PROXY: &str = "localhost,127.0.0.1,::1";

/// Why a sandbox with a list does not start inside another one with a list.
const NESTED: &str = "a sandbox with a network list cannot run inside another sandbox with \
                      one: the kernel allows one seccomp supervisor per process";

/// Room for one `SCM_RIGHTS` control message holding one fd, aligned as `cmsghdr` is.
type ControlBuffer = [u64; 4];

/// Runs `afkd sandbox-net` with `args` and returns its exit code; with a network that reaches
/// nothing it returns only when its program cannot start.
#[must_use]
pub fn launch(args: &[String]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(why) => {
            eprintln!("afkd: sandbox: {why}");
            CANNOT_START
        }
    }
}

/// [`launch`], its failure as a message.
fn run(args: &[String]) -> Result<i32, String> {
    if args == ["--check"] {
        check_floor(true)?;
        return Ok(0);
    }
    let split = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or("usage: afkd sandbox-net [--list ENTRY…]… -- PROGRAM [ARG…]")?;
    let (program, rest) = args[split + 1..]
        .split_first()
        .ok_or("no program after --")?;
    let network = Network::from_args(&args[..split])?;
    let listed = !network.reaches_nothing();
    check_floor(listed)?;
    if listed {
        listed_launch(network, program, rest)
    } else {
        let walls = Walls::new(&network, None).map_err(|err| format!("no walls: {err}"))?;
        walls
            .raise()
            .map_err(|err| format!("cannot raise its walls: {err}"))?;
        let err = Command::new(program).args(rest).exec();
        Err(format!("cannot run {program}: {err}"))
    }
}

/// The launch of a sandbox with a list, as the module says.
fn listed_launch(network: Network, program: &str, rest: &[String]) -> Result<i32, String> {
    let proxy_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| {
        match (err.raw_os_error(), std::env::var_os(PROXY_VARIABLE)) {
            (Some(libc::EACCES), Some(_)) => NESTED.to_owned(),
            (Some(libc::EACCES), None) => {
                "a sandbox with a network list cannot run inside one whose network is empty"
                    .to_owned()
            }
            _ => format!("cannot open its proxy: {err}"),
        }
    })?;
    let port = proxy_listener
        .local_addr()
        .map_err(|err| format!("cannot open its proxy: {err}"))?
        .port();
    let url = format!("http://127.0.0.1:{port}");
    let walls = Walls::new(&network, Some(port)).map_err(|err| format!("no walls: {err}"))?;
    let (ours, theirs) =
        UnixStream::pair().map_err(|err| format!("cannot reach its child: {err}"))?;

    let mut command = Command::new(program);
    command.args(rest).env(PROXY_VARIABLE, &url);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env(name, &url).env(name.to_ascii_lowercase(), &url);
    }
    command
        .env("NO_PROXY", NO_PROXY)
        .env("no_proxy", NO_PROXY)
        .env("NODE_USE_ENV_PROXY", "1");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        let afkd = std::env::args_os().next().unwrap_or_default();
        command.env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -o ProxyCommand=\"'{}' {NET_CONNECTOR} %h %p\"",
                afkd.to_string_lossy()
            ),
        );
    }
    let theirs_fd = theirs.as_raw_fd();
    // SAFETY: the hook runs in the child between `fork` and `exec`, and makes only syscalls
    // on data built before: the walls, then one `sendmsg` of the filter's listener on a
    // socket the parent made, from a buffer on the stack.
    unsafe {
        command.pre_exec(move || {
            let notifications = walls.raise()?.ok_or(io::ErrorKind::InvalidInput)?;
            send_fd(theirs_fd, notifications)?;
            libc::close(notifications);
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|err| {
        if err.raw_os_error() == Some(libc::EBUSY) {
            NESTED.to_owned()
        } else {
            format!("cannot run {program}: {err}")
        }
    })?;
    drop(theirs);
    // The child gets these through the process group; the launcher waits for it to end.
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: setting a signal's disposition to ignored.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let notifications =
        recv_fd(&ours).map_err(|err| format!("no listener from its child: {err}"))?;
    let admitted = Arc::new(Admitted::default());
    let supervisor = Supervisor::new(notifications, network.clone(), port, Arc::clone(&admitted));
    thread::spawn(move || supervisor.serve());
    let proxy = Proxy::new(proxy_listener, network, admitted, system_resolve);
    thread::spawn(move || proxy.serve());
    let status = child
        .wait()
        .map_err(|err| format!("cannot wait for {program}: {err}"))?;
    Ok(ended_as(status))
}

/// The exit code that ends the launcher as its child ended: the child's code, or, for a
/// child a signal killed, the same signal raised on the launcher.
fn ended_as(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    let signal = status.signal().unwrap_or(libc::SIGKILL);
    // SAFETY: restoring the default disposition and raising the signal on this process.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
    128 + signal
}

/// Sends `fd` over the Unix socket `socket` as one `SCM_RIGHTS` message, with one data byte.
/// Async-signal-safe: the message is built on the stack.
#[cfg_attr(
    target_env = "musl",
    expect(
        trivial_numeric_casts,
        reason = "musl's msghdr counts in socklen_t, glibc's in size_t"
    )
)]
fn send_fd(socket: RawFd, fd: RawFd) -> io::Result<()> {
    let mut byte = [0u8];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control: ControlBuffer = [0; 4];
    // SAFETY: an all-zero `msghdr` is an empty message, filled in below.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: `CMSG_SPACE` only computes a size.
    message.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as _;
    // SAFETY: the control buffer holds one `cmsghdr` and an fd, as `CMSG_SPACE` measured, so
    // the first header and its data are inside it.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(fd);
    }
    // SAFETY: the message and every buffer it points at are live for the call.
    if unsafe { libc::sendmsg(socket, &raw const message, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The fd the child sent over `socket` with [`send_fd`].
#[cfg_attr(
    target_env = "musl",
    expect(
        trivial_numeric_casts,
        reason = "musl's msghdr counts in socklen_t, glibc's in size_t"
    )
)]
fn recv_fd(socket: &UnixStream) -> io::Result<OwnedFd> {
    let mut byte = [0u8];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control: ControlBuffer = [0; 4];
    // SAFETY: an all-zero `msghdr` is an empty message, filled in below.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: `CMSG_SPACE` only computes a size, which the buffer holds.
    message.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as _;
    // SAFETY: the message and every buffer it points at are live for the call.
    let received =
        unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC) };
    if received <= 0 {
        return Err(if received == 0 {
            io::Error::new(io::ErrorKind::UnexpectedEof, "the child sent nothing")
        } else {
            io::Error::last_os_error()
        });
    }
    // SAFETY: `recvmsg` filled the control buffer; a header that is there is inside it.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        if header.is_null()
            || (*header).cmsg_level != libc::SOL_SOCKET
            || (*header).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(io::Error::other("the child sent no fd"));
        }
        let fd = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
        Ok(OwnedFd::from_raw_fd(fd))
    }
}
