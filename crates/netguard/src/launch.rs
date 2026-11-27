//! `afkd jail-net`, the launcher a jail starts through (ADR-0084 §2). The confiner puts
//! it in front of `bwrap`: `afkd jail-net <network> -- bwrap … -- <program>`.
//!
//! - With a network that reaches nothing it raises the walls on itself and execs the rest, so
//!   no process of afkd's stays behind.
//! - With a list it binds the sandbox's proxy, starts the rest as its child with the walls
//!   raised between `fork` and `exec`, takes the filter's listener back from it, and serves
//!   the proxy and the supervisor until the child ends, ending as it did. It is outside every
//!   namespace the child makes, so nothing confined can see it.
//! - With `--nest` and a list it also gives its child a control socket, named in
//!   `AFKD_JAIL_NET_CONTROL`, with the child's own network in `AFKD_JAIL_NET`, and serves the
//!   registrations that come over it ([`crate::nest`]).
//! - A launcher with a list that finds `AFKD_JAIL_NET_CONTROL` in its environment raises no
//!   filter and binds no proxy, which the kernel would refuse it. It registers on that
//!   socket as the process it is, and execs its program under the proxy of the nest it was
//!   given, so the jail around it holds its subtree to the meet of the two lists. With no
//!   control socket a list inside a list is refused.

use std::ffi::OsString;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::thread;

use afkd_sandbox::{Network, JAIL_NET, JAIL_NET_CONTROL, NET_CONNECTOR};
use afkd_system::jailchannel::{recv_fd, send_fd};

use crate::admit::Admitted;
use crate::nest::{enroll, serve_control, Nest, Nests, MAX_NESTS};
use crate::proxy::{system_resolve, Proxy};
use crate::supervise::Supervisor;
use crate::walls::{check_floor, Walls};

/// The exit code of a launch that could not start its program, as `env` and `timeout` use.
const CANNOT_START: i32 = 125;

/// The variable a confined `afkd jail-connect` reads the proxy from.
pub(crate) const PROXY_VARIABLE: &str = "AFKD_SANDBOX_PROXY";

/// What `NO_PROXY` holds, so a client reaches the loopback directly, as a `localhost` entry
/// lets it.
const NO_PROXY: &str = "localhost,127.0.0.1,::1";

/// The flag that gives a listed launcher's child a control socket to nest on.
const NEST_FLAG: &str = "--nest";

/// Why a jail with a list does not start inside another one with a list.
const NESTED: &str = "a jail with a network list cannot run inside another jail with \
                      one: the kernel allows one seccomp supervisor per process";

/// Runs `afkd jail-net` with `args` and returns its exit code; with a network that reaches
/// nothing it returns only when its program cannot start.
#[must_use]
pub fn launch(args: &[String]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(why) => {
            eprintln!("afkd: jail: {why}");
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
    // `--nest` is the launcher's own flag, ahead of the network. In a launcher that is itself
    // nested it does nothing, since the outermost control socket serves every depth.
    let (nest, args) = match args.split_first() {
        Some((flag, rest)) if flag == NEST_FLAG => (true, rest),
        _ => (false, args),
    };
    let split = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or("usage: afkd jail-net [--nest] [--list ENTRY…]… -- PROGRAM [ARG…]")?;
    let (program, rest) = args[split + 1..]
        .split_first()
        .ok_or("no program after --")?;
    let network = Network::from_args(&args[..split])?;
    let listed = !network.reaches_nothing();
    check_floor(listed)?;
    if listed {
        match std::env::var_os(JAIL_NET_CONTROL) {
            Some(control) => nested_launch(&control, &network, program, rest),
            None => listed_launch(network, nest, program, rest),
        }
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
///
/// With `nest` its child gets a control socket too, and the registrations over it are served
/// for as long as the child runs.
fn listed_launch(
    network: Network,
    nest: bool,
    program: &str,
    rest: &[String],
) -> Result<i32, String> {
    let proxy_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| {
        match (err.raw_os_error(), std::env::var_os(PROXY_VARIABLE)) {
            (Some(libc::EACCES), Some(_)) => NESTED.to_owned(),
            (Some(libc::EACCES), None) => {
                "a jail with a network list cannot run inside one whose network is empty".to_owned()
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

    let control = nest
        .then(UnixStream::pair)
        .transpose()
        .map_err(|err| format!("cannot open a control socket for its child: {err}"))?;

    let mut command = Command::new(program);
    command.args(rest);
    proxy_env(&mut command, &url);
    // The child's end of the control socket is the one fd handed down without close-on-exec,
    // and its number is the child's to read.
    let control_fd = control.as_ref().map(|(_, theirs)| theirs.as_raw_fd());
    if let Some(fd) = control_fd {
        command
            .env(JAIL_NET_CONTROL, fd.to_string())
            .env(JAIL_NET, network.to_env_value());
    }
    let theirs_fd = theirs.as_raw_fd();
    // SAFETY: the hook runs in the child between `fork` and `exec`, and makes only syscalls
    // on data built before: `fcntl` on the control socket's child end, the walls, then one
    // `sendmsg` of the filter's listener on a socket the parent made, from a buffer on the
    // stack.
    unsafe {
        command.pre_exec(move || {
            if let Some(fd) = control_fd {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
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
    let control = control.map(|(ours, theirs)| {
        drop(theirs);
        ours
    });
    // The child gets these through the process group; the launcher waits for it to end.
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: setting a signal's disposition to ignored.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let notifications =
        recv_fd(&ours).map_err(|err| format!("no listener from its child: {err}"))?;
    let admitted = Arc::new(Admitted::default());
    let outer = Arc::new(Nest {
        network: network.clone(),
        proxy_port: port,
        admitted: Arc::clone(&admitted),
    });
    let tree_root =
        libc::pid_t::try_from(child.id()).map_err(|_| "its child's pid is not a pid".to_owned())?;
    let nests = Arc::new(Nests::new(outer, tree_root, MAX_NESTS));
    let supervisor = Supervisor::new(notifications, Arc::clone(&nests));
    thread::spawn(move || supervisor.serve());
    if let Some(control) = control {
        thread::spawn(move || serve_control(&control, &nests));
    }
    let proxy = Proxy::new(proxy_listener, network, admitted, system_resolve);
    thread::spawn(move || proxy.serve());
    let status = child
        .wait()
        .map_err(|err| format!("cannot wait for {program}: {err}"))?;
    Ok(ended_as(status))
}

/// The launch of a sandbox with a list inside a jail that gave it a control socket,
/// `control` the number of its fd: the launcher does not bind a proxy or raise a filter, but
/// registers on the socket and execs its program under the proxy of the nest it is given, and
/// the network the jail tells its child is the meet. The program runs as this process, the
/// one that registered, so its subtree is the nest's.
fn nested_launch(
    control: &OsString,
    network: &Network,
    program: &str,
    rest: &[String],
) -> Result<i32, String> {
    let control: RawFd = control
        .to_str()
        .and_then(|number| number.parse().ok())
        .ok_or("the control socket of the jail around it is not a descriptor")?;
    let port = enroll(control, network)?;
    let mut lists = std::env::var(JAIL_NET)
        .ok()
        .and_then(|own| Network::from_env_value(&own).ok())
        .map_or_else(Vec::new, |own| own.lists);
    lists.extend(network.lists.iter().cloned());

    let mut command = Command::new(program);
    command.args(rest);
    proxy_env(&mut command, &format!("http://127.0.0.1:{port}"));
    command.env(JAIL_NET, Network::of(lists).to_env_value());
    let err = command.exec();
    Err(format!("cannot run {program}: {err}"))
}

/// Sets the variables a confined client reaches the proxy at `url` by.
fn proxy_env(command: &mut Command, url: &str) {
    command.env(PROXY_VARIABLE, url);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env(name, url).env(name.to_ascii_lowercase(), url);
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
