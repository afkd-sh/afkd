//! A tracked child whose end is watched without reaping it, and whose pipes wait on no other
//! process past that end. [`PipedChild`] owns the child and a pidfd of it. A [`ChildPipe`]
//! waits at most [`DRAIN_GRACE`] for more output once the child has ended, and a [`ChildInput`]
//! takes no more input, however long another process holds the pipe open.
//! [`ChildProcessGroups::end`] then stops what is left and reaps.
//!
//! [`ChildProcessGroups::end`]: crate::subprocess::ChildProcessGroups::end

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStdin, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

use crate::subprocess::Pid;

/// How long more output of a child is waited for once it has ended: enough for what is still
/// on its way, and no wait for a process it left behind. What the pipe already holds by then
/// is read, however late the reader comes for it.
pub const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// A spawned child that is reaped only by [`ChildProcessGroups::end`], so that until then its
/// pid, which is its group's id, cannot be given to another process.
///
/// [`ChildProcessGroups::end`]: crate::subprocess::ChildProcessGroups::end
#[derive(Debug)]
#[must_use = "only `ChildProcessGroups::end` stops what the child left and reaps it"]
pub struct PipedChild {
    child: Child,
    pgid: Pid,
    /// Readable once the child has ended; shared with its pipes.
    pidfd: Arc<OwnedFd>,
}

impl PipedChild {
    /// `child`, which leads the group `pgid`, watched through the `pidfd` that [`watch`] gave.
    pub(crate) fn new(child: Child, pgid: Pid, pidfd: OwnedFd) -> Self {
        Self {
            child,
            pgid,
            pidfd: Arc::new(pidfd),
        }
    }

    /// The child's process group, which is its pid.
    #[must_use]
    pub fn pgid(&self) -> Pid {
        self.pgid
    }

    /// The child's stdin, where it was piped and not yet taken.
    pub fn take_stdin(&mut self) -> Option<ChildInput> {
        let pipe = self.child.stdin.take()?;
        Some(ChildInput {
            pipe: File::from(OwnedFd::from(pipe)),
            pidfd: Arc::clone(&self.pidfd),
        })
    }

    /// The child's stdout, where it was piped and not yet taken.
    pub fn take_stdout(&mut self) -> Option<ChildPipe> {
        let pipe = self.child.stdout.take()?;
        Some(self.output(pipe.into()))
    }

    /// The child's stderr, where it was piped and not yet taken.
    pub fn take_stderr(&mut self) -> Option<ChildPipe> {
        let pipe = self.child.stderr.take()?;
        Some(self.output(pipe.into()))
    }

    /// Waits for the child to end, and leaves it unreaped.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a child that cannot be waited on.
    pub fn wait_exit(&self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = peek_exit(self.pgid, 0)? {
                return Ok(status);
            }
        }
    }

    /// How the child ended, or `None` while it runs; it is left unreaped either way.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a child that cannot be waited on.
    pub fn try_exit(&self) -> io::Result<Option<ExitStatus>> {
        peek_exit(self.pgid, libc::WNOHANG)
    }

    /// Kills the child, should it still run outside its group, and reaps it.
    pub(crate) fn reap(mut self) -> io::Result<ExitStatus> {
        // Nothing to a child that has ended: it is still unreaped, so the pid is its own.
        let _ = self.child.kill();
        self.child.wait()
    }

    /// `pipe`, an output of this child, to be read.
    fn output(&self, pipe: OwnedFd) -> ChildPipe {
        ChildPipe {
            pipe: File::from(pipe),
            pidfd: Arc::clone(&self.pidfd),
            drain: Drain::Running,
        }
    }
}

/// The stdin of a [`PipedChild`]: it writes as the pipe does while the child runs, and fails
/// with [`io::ErrorKind::BrokenPipe`] once the child has ended, whoever else holds the pipe's
/// other end.
#[derive(Debug)]
pub struct ChildInput {
    /// Non-blocking, as [`watch`] left it, so that no write waits past the child's end.
    pipe: File,
    pidfd: Arc<OwnedFd>,
}

impl Write for ChildInput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let [room, ended] = poll_ready(
                &self.pipe,
                PollFlags::POLLOUT,
                Some(&self.pidfd),
                PollTimeout::NONE,
            )?;
            if ended {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if room {
                match self.pipe.write(buf) {
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    written => return written,
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One output of a [`PipedChild`]: it reads as the pipe does while the child runs. Once the
/// reader sees that the child has ended, it waits at most [`DRAIN_GRACE`] for more output, then
/// reads only what the pipe holds by then and reports end of file. So a slow reader loses
/// nothing the child wrote, and a process still writing cannot hold it.
#[derive(Debug)]
pub struct ChildPipe {
    pipe: File,
    pidfd: Arc<OwnedFd>,
    drain: Drain,
}

/// How far the reading of a [`ChildPipe`] has got.
#[derive(Debug, Clone, Copy)]
enum Drain {
    /// The child has not been seen to end: the pipe is waited on without limit.
    Running,
    /// The child has ended: more output is waited for until then.
    Waiting(Instant),
    /// The wait is over: this many bytes of what the pipe held then are still to be read.
    Rest(usize),
}

impl ChildPipe {
    /// Waits until a read of the pipe will not block, its end included, and returns the most
    /// bytes that read may take: none once the pipe is given up.
    fn await_output(&mut self) -> io::Result<usize> {
        loop {
            let (pidfd, timeout) = match self.drain {
                Drain::Running => (Some(&*self.pidfd), PollTimeout::NONE),
                Drain::Waiting(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.drain = Drain::Rest(bytes_held(&self.pipe)?);
                        continue;
                    }
                    // The child's end is known, so its pidfd is left out.
                    (
                        None,
                        PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX),
                    )
                }
                Drain::Rest(bytes) => return Ok(bytes),
            };
            let [output, ended] = poll_ready(&self.pipe, PollFlags::POLLIN, pidfd, timeout)?;
            if ended {
                self.drain = Drain::Waiting(Instant::now() + DRAIN_GRACE);
            }
            if output {
                return Ok(usize::MAX);
            }
        }
    }
}

impl Read for ChildPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let most = self.await_output()?.min(buf.len());
        // A read of no bytes returns at once.
        let read = self.pipe.read(&mut buf[..most])?;
        if let Drain::Rest(left) = &mut self.drain {
            *left -= read;
        }
        Ok(read)
    }
}

/// A pidfd of the child `pid`, which the caller has not reaped. Its `stdin`, where piped, is
/// made non-blocking, as [`ChildInput`] needs it.
pub(crate) fn watch(pid: Pid, stdin: Option<&ChildStdin>) -> io::Result<OwnedFd> {
    if let Some(stdin) = stdin {
        // A pipe's write end has no other status flag to keep.
        fcntl(stdin, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    }
    // SAFETY: `pidfd_open(2)` takes a pid and a flags word, and no pointer.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid.as_raw(), 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call just made this descriptor, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// Polls `pipe` for `events`, and `pidfd`, when given, for its process's end: whether each is
/// ready. Neither is when `timeout` passed or a signal interrupted the wait.
fn poll_ready(
    pipe: &File,
    events: PollFlags,
    pidfd: Option<&OwnedFd>,
    timeout: PollTimeout,
) -> io::Result<[bool; 2]> {
    let pipe = PollFd::new(pipe.as_fd(), events);
    let mut fds = Vec::from([pipe]);
    fds.extend(pidfd.map(|fd| PollFd::new(fd.as_fd(), PollFlags::POLLIN)));
    match poll(&mut fds, timeout) {
        Ok(_) | Err(Errno::EINTR) => {}
        Err(err) => return Err(err.into()),
    }
    let ready = |at: usize| {
        fds.get(at)
            .and_then(PollFd::revents)
            .is_some_and(|events| !events.is_empty())
    };
    Ok([ready(0), ready(1)])
}

/// How many bytes `pipe` holds, unread.
fn bytes_held(pipe: &File) -> io::Result<usize> {
    let mut held: libc::c_int = 0;
    // SAFETY: `FIONREAD` writes one `c_int` to `held`, which outlives the call.
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut held) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(usize::try_from(held).unwrap_or(0))
}

/// How the child `pid` ended, by `waitid(2)` with `WNOWAIT`, which leaves it to be reaped:
/// `None` while it runs under `WNOHANG` in `flags`. Not nix's `waitid`, which cannot name a
/// real-time signal.
fn peek_exit(pid: Pid, flags: libc::c_int) -> io::Result<Option<ExitStatus>> {
    // SAFETY: `siginfo_t` is plain data, for which all zeroes is a value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `waitid(2)` writes only to `info`, which outlives the call.
        let done = unsafe {
            libc::waitid(
                libc::P_PID,
                pid.as_raw() as libc::id_t,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | flags,
            )
        };
        if done == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    // SAFETY: `si_pid` and `si_status` read what `waitid` filled in for a child's state
    // change, or the zeroes above where there was none.
    let (ended, status) = unsafe { (info.si_pid(), info.si_status()) };
    if ended == 0 {
        return Ok(None);
    }
    // The wait status `wait(2)` would give for the same end.
    let raw = match info.si_code {
        libc::CLD_EXITED => status << 8,
        libc::CLD_DUMPED => status | 0x80,
        _ => status,
    };
    Ok(Some(ExitStatus::from_raw(raw)))
}
