//! The pty read helpers of `common.rs` end once their child has exited, whoever else holds
//! the slave: [`open_pty`] opens both ends close-on-exec so no other test's child inherits
//! them, and [`read_pty_until_exit`] / [`drain_exited_pty`] bound a read that a stray
//! holder would otherwise keep waiting for an `EIO` that never comes.

use std::os::fd::{AsFd, AsRawFd};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use crate::common::*;

/// How long a test waits for a read that must end at once: far over the helpers' own bound.
const READ_BUDGET: Duration = Duration::from_secs(20);

/// Whether `fd` is close-on-exec.
fn close_on_exec(fd: &impl AsRawFd) -> bool {
    // SAFETY: `F_GETFD` takes no argument and `fd` is open for the call.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    assert!(
        flags >= 0,
        "F_GETFD failed: {}",
        std::io::Error::last_os_error()
    );
    flags & libc::FD_CLOEXEC != 0
}

/// A process that holds `slave` as its stdin and sleeps: the stray holder another test's
/// child would be, kept from ever ending the master's read.
fn hold_slave(slave: std::os::fd::OwnedFd) -> Daemon {
    let mut cmd = Command::new("sleep");
    cmd.arg("60")
        .stdin(Stdio::from(slave))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    arm_pdeathsig(&mut cmd);
    Daemon::new(cmd.spawn().expect("spawn sleep"))
}

/// A `sh` that writes `colour` to its stderr, the pty's `slave`.
fn spawn_writer(slave: std::os::fd::OwnedFd) -> std::process::Child {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "printf colour >&2"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(slave));
    arm_pdeathsig(&mut cmd);
    // `cmd` owns the parent's slave handle until it is dropped when this fn returns, which
    // leaves the child, and the stray holder, the only ones.
    cmd.spawn().expect("spawn sh")
}

#[test]
fn open_pty_opens_both_ends_close_on_exec() {
    let (master, slave) = open_pty(None);
    assert!(close_on_exec(&master), "the master is inheritable");
    assert!(close_on_exec(&slave), "the slave is inheritable");
}

#[test]
fn a_pty_read_ends_once_its_child_exits_though_another_process_holds_the_slave() {
    let (master, slave) = open_pty(None);
    let _holder = hold_slave(slave.try_clone().expect("dup the slave"));
    let child = spawn_writer(slave);
    let exit = pidfd(&child);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut raw = Vec::new();
        read_pty_until_exit(master.as_fd(), exit.as_fd(), |bytes| {
            raw.extend_from_slice(bytes);
        });
        let _ = tx.send(raw);
    });
    let raw = rx
        .recv_timeout(READ_BUDGET)
        .expect("the read did not end within 20 s though its child had exited");
    assert!(
        String::from_utf8_lossy(&raw).contains("colour"),
        "the read lost the child's bytes: {raw:?}"
    );
    let mut child = child;
    child.wait().expect("reap the writer");
}

#[test]
fn an_exited_childs_pty_drain_ends_though_another_process_holds_the_slave() {
    let (master, slave) = open_pty(None);
    let _holder = hold_slave(slave.try_clone().expect("dup the slave"));
    let mut child = spawn_writer(slave);
    child.wait().expect("reap the writer");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut raw = Vec::new();
        drain_exited_pty(master.as_fd(), |bytes| raw.extend_from_slice(bytes));
        let _ = tx.send(raw);
    });
    let raw = rx
        .recv_timeout(READ_BUDGET)
        .expect("the drain did not end within 20 s though its child had exited");
    assert!(
        String::from_utf8_lossy(&raw).contains("colour"),
        "the drain lost the child's bytes: {raw:?}"
    );
}
