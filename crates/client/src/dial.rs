//! The dial every one-shot CLI verb shares: resolve the endpoint as `afkd top` does, connect
//! with the single password prompt, and read frames until an answer or a deadline. A verb is a
//! one-shot client, which the daemon sends no snapshot; only the few that read the whole
//! service list attach in full.

use std::io::BufReader;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use afkd_wire::endpoint::resolve_target;
use afkd_wire::proto::{Command, Frame};
use afkd_wire::transport::{write_frame, ControlStream};

use crate::top::{
    attach, connect, prompt_password, read_loop, AttachError, AttachFault, Attached, Connected,
    Target,
};

/// The TCP endpoint `target` resolves to, or `None` for the local daemon. It carries no
/// password yet: [`dial`] asks for one if the daemon wants it.
pub(crate) fn remote(target: Option<String>) -> Option<Target> {
    resolve_target(target).map(|addr| Target::Tcp {
        addr,
        password: None,
    })
}

/// Dials `target` as a one-shot client, which the daemon sends no snapshot, or the sentence
/// saying why not. See [`dialled`] for the password prompt.
pub(crate) fn dial(target: &mut Target) -> Result<Connected, String> {
    dialled(target, connect)
}

/// Attaches to `target` and reads its whole service list, for the verbs that need it (`cloud`'s
/// join and leave, the reload's arm read), or the sentence saying why not.
pub(crate) fn dial_attached(target: &mut Target) -> Result<Attached, String> {
    dialled(target, attach)
}

/// Opens a connection to `target` with `open`, the one place the password is asked for. A
/// gated endpoint dialled with no password is prompted once and redialled, but not on an empty
/// answer (a scripted EOF): that would report the daemon's generic reject instead of the
/// missing credential.
fn dialled<T>(
    target: &mut Target,
    open: fn(&Target) -> Result<T, AttachError>,
) -> Result<T, String> {
    match open(target) {
        Ok(connection) => Ok(connection),
        Err(err) if err.fault == AttachFault::Challenged => {
            let entered = prompt_password().unwrap_or_default();
            if entered.is_empty() {
                return Err(format!(
                    "{} requires a password - type it at the prompt or pipe it on stdin",
                    target.label()
                ));
            }
            if let Target::Tcp { password, .. } = target {
                *password = Some(entered);
            }
            open(target).map_err(|err| err.message)
        }
        Err(err) => Err(err.message),
    }
}

/// The daemon's frames, read on a detached thread named `thread`, rather than a socket read
/// timeout, which mid-line would leave `read_line`'s partial bytes unspecified.
pub(crate) fn listen(reader: BufReader<ControlStream>, thread: &str) -> mpsc::Receiver<Frame> {
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name(thread.into())
        .spawn(move || read_loop(reader, &frames_tx))
        .ok();
    frames_rx
}

/// Dials `target`, sends one read-only query, and hands back the frames that follow it.
pub(crate) fn ask(
    target: &mut Target,
    command: Command,
    thread: &str,
) -> Result<mpsc::Receiver<Frame>, String> {
    let Connected {
        reader,
        mut write_half,
    } = dial(target)?;
    write_frame(&mut write_half, &Frame::Command(command))
        .map_err(|err| format!("cannot send the query: {err}"))?;
    Ok(listen(reader, thread))
}

/// The first frame `pick` answers for within `wait`, or `None`. Everything else on the
/// connection (live events, other clients' answers) is ignored; a closed connection and a
/// silent daemon are the same verdict.
pub(crate) fn await_frame<T>(
    frames: &mpsc::Receiver<Frame>,
    wait: Duration,
    mut pick: impl FnMut(Frame) -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + wait;
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        if let Some(answer) = pick(frames.recv_timeout(remaining).ok()?) {
            return Some(answer);
        }
    }
}

/// The diagnostic for a daemon that took the query and said nothing, as an older daemon
/// that decoded it to `Command::Unknown` does.
pub(crate) fn silent(endpoint: &str) -> String {
    format!("the daemon at {endpoint} did not answer")
}
