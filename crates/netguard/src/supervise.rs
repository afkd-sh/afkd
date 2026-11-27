//! The supervisor (ADR-0084 §4): it takes every `connect`, `bind` and `listen` the filter
//! stops, checks it with [`crate::decide`], and makes the call itself on a duplicate of the
//! process's socket, with its own copy of the address, then answers with the result. It
//! never lets the kernel go on with the process's own arguments, so a thread that swaps the
//! address or the socket after the check changes nothing.
//!
//! A Unix path is resolved inside the process's own root, so the supervisor reaches only the
//! files the sandbox sees.
//!
//! It decides each call by the nest the calling thread falls under ([`crate::nest`]): the
//! deepest nested launcher among its ancestors that registered, else the launcher's own list.
//! The supervisor makes every `connect` itself, outside the confined Landlock domain, so a
//! nest's proxy needs no Landlock rule for its port.

use std::ffi::{CString, OsStr};
use std::io::{self, Write as _};
use std::mem::{size_of, zeroed};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use crate::decide::{decide, decide_listen, read_address, Address, Call, Verdict};
use crate::nest::{Nest, Nests};

/// The longest address the supervisor reads: a `sockaddr_storage`.
const ADDRESS_MAX: usize = size_of::<libc::sockaddr_storage>();

/// The longest path a Unix socket address holds, its terminating NUL left out.
const UNIX_PATH_MAX: usize = 107;

/// `openat2`'s `RESOLVE_IN_ROOT`: `/` and `..` stop at the directory resolved from.
const RESOLVE_IN_ROOT: u64 = 0x10;
/// `openat2`'s `RESOLVE_NO_MAGICLINKS`: no `/proc/<pid>/fd/<n>` hop inside the path.
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;

/// `struct open_how`.
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// What the supervisor knows of its sandbox.
#[derive(Debug)]
pub(crate) struct Supervisor {
    /// The filter's listener.
    listener: OwnedFd,
    /// The outer list and the nests registered under it: each call is decided by the nest
    /// its thread falls under, which holds the list, the proxy's port and where the proxy's
    /// connections are noted.
    nests: Arc<Nests>,
}

impl Supervisor {
    /// The supervisor of the filter whose listener is `listener`, deciding by `nests`.
    pub(crate) fn new(listener: OwnedFd, nests: Arc<Nests>) -> Self {
        Self { listener, nests }
    }

    /// Answers the filter's notifications until its listener closes, each on a thread of its
    /// own, so a `connect` that blocks holds up no other call.
    pub(crate) fn serve(self) {
        let this = Arc::new(self);
        loop {
            // SAFETY: an all-zero `seccomp_notif` is the empty request the ioctl fills.
            let mut notif: libc::seccomp_notif = unsafe { zeroed() };
            // SAFETY: the listener is live, and the ioctl writes one `seccomp_notif`.
            let received = unsafe {
                libc::ioctl(
                    this.listener.as_raw_fd(),
                    libc::SECCOMP_IOCTL_NOTIF_RECV,
                    &raw mut notif,
                )
            };
            if received != 0 {
                match io::Error::last_os_error().raw_os_error() {
                    // A signal, or a process that died between the stop and the read.
                    Some(libc::EINTR | libc::ENOENT) => continue,
                    _ => return,
                }
            }
            let this = Arc::clone(&this);
            thread::spawn(move || this.answer(&notif));
        }
    }

    /// Decides and answers one notification.
    fn answer(&self, notif: &libc::seccomp_notif) {
        let (val, error) = match self.handle(notif) {
            Ok(val) => (val, 0),
            Err(errno) => (0, -errno),
        };
        let mut resp = libc::seccomp_notif_resp {
            id: notif.id,
            val,
            error,
            flags: 0,
        };
        // SAFETY: the listener is live, and the ioctl reads one `seccomp_notif_resp`. A
        // process that died meanwhile makes it fail, with nothing left to answer.
        unsafe {
            libc::ioctl(
                self.listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SEND,
                &raw mut resp,
            );
        }
    }

    /// The result of the call `notif` stopped, made by the supervisor, or the errno to fail it
    /// with.
    fn handle(&self, notif: &libc::seccomp_notif) -> Result<i64, i32> {
        let args = notif.data.args;
        let tid = notif.pid as libc::pid_t;
        let thread = pidfd(tid)?;
        self.still_waiting(notif.id)?;
        let socket = steal_fd(&thread, args[0] as RawFd)?;
        let nr = libc::c_long::from(notif.data.nr);
        if nr == libc::SYS_listen {
            let verdict = decide_listen(inet_name(&socket));
            return self.perform(verdict, || {
                // SAFETY: `listen` on a live socket fd, with the backlog the process asked.
                unsafe { libc::listen(socket.as_raw_fd(), args[1] as libc::c_int) }
            });
        }
        let call = if nr == libc::SYS_connect {
            Call::Connect
        } else if nr == libc::SYS_bind {
            Call::Bind
        } else {
            return Err(libc::ENOSYS);
        };
        let length = usize::try_from(args[2]).map_err(|_| libc::EINVAL)?;
        if length > ADDRESS_MAX {
            return Err(libc::EINVAL);
        }
        let bytes = read_memory(tid, args[1], length)?;
        // The pid could have been reused between the stop and the read.
        self.still_waiting(notif.id)?;
        let address = read_address(&bytes)?;
        // The nest is the thread's own, and the walk reads the thread's ancestry, so the pid
        // could be reused once more.
        let nest = self.nests.governing(tid)?;
        self.still_waiting(notif.id)?;
        let verdict = decide(call, &address, &nest.network, nest.proxy_port);
        if let (Verdict::Perform, Address::UnixPath(path)) = (&verdict, &address) {
            return unix_call(call, &socket, tid, path);
        }
        let answer = self.perform(verdict, || {
            let fd = socket.as_raw_fd();
            let addr = bytes.as_ptr().cast::<libc::sockaddr>();
            let len = bytes.len() as libc::socklen_t;
            // SAFETY: `addr` points at `len` bytes of the supervisor's own copy.
            unsafe {
                match call {
                    Call::Connect => libc::connect(fd, addr, len),
                    Call::Bind => libc::bind(fd, addr, len),
                }
            }
        });
        // A connection to the proxy is noted before the process hears it is made, a
        // non-blocking one still on its way included, so the proxy knows it as its own.
        let started = matches!(answer, Ok(_) | Err(libc::EINPROGRESS));
        if call == Call::Connect && started && is_proxy(&nest, &address) {
            if let Some(local) = inet_name(&socket) {
                nest.admitted.note(local);
            }
        }
        answer
    }

    /// Makes the call `syscall` makes when `verdict` lets it, naming a refusal on the step's
    /// stderr.
    #[expect(
        clippy::unused_self,
        reason = "a method, so every answer goes out through the supervisor"
    )]
    fn perform(&self, verdict: Verdict, syscall: impl FnOnce() -> libc::c_int) -> Result<i64, i32> {
        match verdict {
            Verdict::Perform => result(syscall()),
            Verdict::Refuse(errno, what) => {
                if let Some(what) = what {
                    refusal(&what);
                }
                Err(errno)
            }
        }
    }

    /// `Ok` while the process that made notification `id` still waits for its answer.
    fn still_waiting(&self, id: u64) -> Result<(), i32> {
        let mut id = id;
        // SAFETY: the listener is live, and the ioctl reads one `u64`.
        let valid = unsafe {
            libc::ioctl(
                self.listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_ID_VALID,
                &raw mut id,
            )
        };
        if valid == 0 {
            Ok(())
        } else {
            Err(libc::ESRCH)
        }
    }
}

/// Whether `address` is `nest`'s own proxy.
fn is_proxy(nest: &Nest, address: &Address) -> bool {
    matches!(address, Address::Inet(to)
        if to.ip().to_canonical() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            && to.port() == nest.proxy_port)
}

/// Writes one line of a refusal to the step's stderr.
pub(crate) fn refusal(what: &str) {
    let _ = writeln!(io::stderr(), "afkd: jail refused {what}");
}

/// A pidfd for thread `tid`.
fn pidfd(tid: libc::pid_t) -> Result<OwnedFd, i32> {
    // SAFETY: `pidfd_open` makes a new fd or fails.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, tid, libc::PIDFD_THREAD) };
    owned(fd)
}

/// A duplicate in this process of the process's fd `target`, which shares its socket.
fn steal_fd(thread: &OwnedFd, target: RawFd) -> Result<OwnedFd, i32> {
    // SAFETY: `pidfd_getfd` makes a new fd or fails.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_getfd, thread.as_raw_fd(), target, 0u32) };
    owned(fd)
}

/// The fd a syscall returned, owned, or its errno.
fn owned(fd: libc::c_long) -> Result<OwnedFd, i32> {
    if fd < 0 {
        return Err(errno());
    }
    // SAFETY: the syscall returned a new fd, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The `length` bytes at `address` in thread `tid`'s memory.
fn read_memory(tid: libc::pid_t, address: u64, length: usize) -> Result<Vec<u8>, i32> {
    let mut bytes = vec![0u8; length];
    let local = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: length,
    };
    let remote = libc::iovec {
        iov_base: address as *mut libc::c_void,
        iov_len: length,
    };
    // SAFETY: `local` is `bytes`, `length` long; the remote range is the kernel's to check.
    let read = unsafe { libc::process_vm_readv(tid, &raw const local, 1, &raw const remote, 1, 0) };
    if usize::try_from(read).ok() != Some(length) {
        return Err(libc::EFAULT);
    }
    Ok(bytes)
}

/// The address a TCP socket is bound at, `None` for any other socket.
fn inet_name(socket: &OwnedFd) -> Option<SocketAddr> {
    // SAFETY: an all-zero `sockaddr_storage` is a valid buffer for `getsockname`.
    let mut storage: libc::sockaddr_storage = unsafe { zeroed() };
    let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: the buffer is `len` bytes, and the call writes at most that.
    let named = unsafe {
        libc::getsockname(
            socket.as_raw_fd(),
            (&raw mut storage).cast::<libc::sockaddr>(),
            &raw mut len,
        )
    };
    if named != 0 {
        return None;
    }
    // SAFETY: the kernel wrote `len` bytes of `storage`.
    let bytes =
        unsafe { std::slice::from_raw_parts((&raw const storage).cast::<u8>(), len as usize) };
    match read_address(bytes) {
        Ok(Address::Inet(at)) => Some(at),
        _ => None,
    }
}

/// A `connect` or `bind` to the Unix socket at `path`, resolved inside thread `tid`'s own
/// root, or its working directory for a relative path, and made through `/proc/self/fd`.
fn unix_call(call: Call, socket: &OwnedFd, tid: libc::pid_t, path: &[u8]) -> Result<i64, i32> {
    let path = Path::new(OsStr::from_bytes(path));
    let base = if path.is_absolute() { "root" } else { "cwd" };
    let base = open_path(None, format!("/proc/{tid}/{base}").as_bytes(), 0)?;
    let relative = path.strip_prefix("/").unwrap_or(path);
    match call {
        // The socket itself, so a symlink in its last component resolves in the root too.
        Call::Connect => {
            let target = resolve(&base, relative)?;
            let via = format!("/proc/self/fd/{}", target.as_raw_fd());
            sun_call(call, socket, via.as_bytes())
        }
        Call::Bind => {
            let name = relative.file_name().ok_or(libc::EINVAL)?;
            let dir = resolve(&base, relative.parent().unwrap_or(Path::new("")))?;
            let mut via = format!("/proc/self/fd/{}/", dir.as_raw_fd()).into_bytes();
            via.extend_from_slice(name.as_bytes());
            sun_call(call, socket, &via)
        }
    }
}

/// An `O_PATH` fd for `path` beneath `base`, `/` and `..` stopping at `base`.
fn resolve(base: &OwnedFd, path: &Path) -> Result<OwnedFd, i32> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    open_path(
        Some(base),
        path.as_os_str().as_bytes(),
        RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS,
    )
}

/// `openat2` of `path` with `O_PATH`, from `base` or the current directory.
fn open_path(base: Option<&OwnedFd>, path: &[u8], resolve: u64) -> Result<OwnedFd, i32> {
    let path = CString::new(path).map_err(|_| libc::EINVAL)?;
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve,
    };
    let dir = base.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: `path` is NUL-terminated and `how` a live `open_how` of the size given.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            path.as_ptr(),
            &raw const how,
            size_of::<OpenHow>(),
        )
    };
    owned(fd)
}

/// A `connect` or `bind` of `socket` to the Unix path `target`.
fn sun_call(call: Call, socket: &OwnedFd, target: &[u8]) -> Result<i64, i32> {
    if target.len() > UNIX_PATH_MAX {
        return Err(libc::ENAMETOOLONG);
    }
    // SAFETY: an all-zero `sockaddr_un` is a valid empty address.
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, &byte) in addr.sun_path.iter_mut().zip(target) {
        *slot = byte as libc::c_char;
    }
    let len = (size_of::<libc::sa_family_t>() + target.len() + 1) as libc::socklen_t;
    let fd = socket.as_raw_fd();
    let addr = (&raw const addr).cast::<libc::sockaddr>();
    // SAFETY: `addr` is a live `sockaddr_un` at least `len` bytes long.
    result(unsafe {
        match call {
            Call::Connect => libc::connect(fd, addr, len),
            Call::Bind => libc::bind(fd, addr, len),
        }
    })
}

/// A syscall's `0` as `Ok`, its `-1` as the errno it set.
fn result(returned: libc::c_int) -> Result<i64, i32> {
    if returned < 0 {
        Err(errno())
    } else {
        Ok(i64::from(returned))
    }
}

/// The calling thread's errno.
fn errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}
