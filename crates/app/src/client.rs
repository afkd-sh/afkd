//! The dial every one-shot CLI verb shares: resolve the endpoint as `afkd top` does, attach
//! with the single password prompt, and read frames until an answer or a deadline.

use std::io::BufReader;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::default_config_path;
use crate::host::ControlStream;
use crate::proto::{Command, Frame};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, AttachFault, Attached, Target,
};

/// The TCP endpoint `target` resolves to, or `None` for the local daemon. The config is read
/// best-effort for the `top { }` defaults.
pub(crate) fn remote(target: Option<String>) -> Option<Target> {
    let config = default_config_path().ok().and_then(crate::load_quiet);
    let spec = resolve_target(target, config.as_ref());
    spec.addr.map(|addr| Target::Tcp {
        addr,
        password: spec.stored_password,
    })
}

/// Attaches to `target`, or the sentence saying why not. A gated endpoint dialled with no
/// password is prompted once and redialled, but not on an empty answer (a scripted EOF): that
/// would report the daemon's generic reject instead of the missing credential.
pub(crate) fn dial(target: &mut Target) -> Result<Attached, String> {
    match attach(target) {
        Ok(attached) => Ok(attached),
        Err(err) if err.fault == AttachFault::Challenged => {
            let entered = prompt_password().unwrap_or_default();
            if entered.is_empty() {
                return Err(format!(
                    "{} requires a password - set it in the client's `top {{ password }}`",
                    target.label()
                ));
            }
            if let Target::Tcp { password, .. } = target {
                *password = Some(entered);
            }
            attach(target).map_err(|err| err.message)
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
    let Attached {
        reader,
        mut write_half,
        ..
    } = dial(target)?;
    write_frame(&mut write_half, &Frame::Command(command))
        .map_err(|err| format!("cannot send the query: {err}"))?;
    Ok(listen(reader, thread))
}

/// The first frame `pick` answers for within `wait`, or `None`. Everything else on the
/// connection (the snapshot, backfill, live events) is ignored; a closed connection and a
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
