use std::io;

use nix::sys::signal::{kill, Signal};
use nix::sys::wait::waitpid;
use nix::unistd::{fork, pause, ForkResult, Pid};

/// A forked child that holds a copy of every fd its parent had open at the fork, as a child
/// between `fork` and `exec` does, until it is let go: a lock the parent drops meanwhile stays
/// held through the child's copy of its open file description.
///
/// The child opens nothing of its own, so it holds no fd another holder's child could copy,
/// and it waits for a signal rather than on a pipe. Dropping the holder lets the child go and
/// reaps it, so a panicking test leaves no child behind.
#[derive(Debug)]
pub struct ForkedHolder {
    child: Pid,
    let_go: bool,
}

impl ForkedHolder {
    /// Forks the child, which holds its copies until [`let_go`](Self::let_go) or the drop.
    ///
    /// # Errors
    ///
    /// The `fork(2)` failure, such as `EAGAIN` at the process limit.
    pub fn fork() -> io::Result<Self> {
        // SAFETY: the child of a multi-threaded process may only make async-signal-safe
        // calls, and it makes one, `pause(2)`, in a loop it never leaves: it allocates
        // nothing, takes no lock, drops nothing and never returns into the parent's code. It
        // ends only by the `SIGKILL` `let_go` sends, which no handler it inherited can catch.
        match unsafe { fork() }? {
            ForkResult::Child => loop {
                pause();
            },
            ForkResult::Parent { child } => Ok(Self {
                child,
                let_go: false,
            }),
        }
    }

    /// Lets the child go without waiting for it to exit, so its copies close a moment later,
    /// as a child's do once it execs. A second call does nothing.
    pub fn let_go(&mut self) {
        if !self.let_go {
            self.let_go = true;
            // The pid is this process's unreaped child, so it cannot name another process.
            let _ = kill(self.child, Signal::SIGKILL);
        }
    }
}

impl Drop for ForkedHolder {
    fn drop(&mut self) {
        self.let_go();
        // Reap the child by its own pid, never another test's. An `ECHILD` means something
        // else reaped it, which leaves nothing to do.
        let _ = waitpid(self.child, None);
    }
}
