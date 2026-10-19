//! The dial every one-shot CLI verb shares (`status`, `runs`, `doctor`, `validate`, `reload`,
//! `queue` and the five control verbs): resolve the endpoint as `afkd top` does, attach with
//! the single-prompt redial, and read the daemon's frames off a reader thread until an answer
//! or a deadline.

use std::io::BufReader;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::default_config_path;
use crate::host::ControlStream;
use crate::proto::{Command, Frame};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};

/// The TCP endpoint `target` resolves to, or `None` when it resolves to the local daemon —
/// each caller's own local arm.
///
/// afkd.conf is read best-effort for the client `top { }` defaults, exactly as `run_top`
/// does: a load failure just means no configured endpoint/password, not a fatal.
pub(crate) fn remote(target: Option<String>) -> Option<Target> {
    let config = default_config_path().ok().and_then(crate::load_quiet);
    let spec = resolve_target(target, config.as_ref());
    spec.addr.map(|addr| Target::Tcp {
        addr,
        password: spec.stored_password,
    })
}

/// Attach to `target`, or the sentence saying why not.
///
/// A gated endpoint dialled with no password (ADR-0060 §6 amendment) is prompted once and
/// redialled, the two-step `run_top` takes. `prompt_password` is best-effort about the
/// terminal, so a piped secret works — but an **empty** answer (an EOF on a scripted
/// invocation, which reads back as `Ok("")`) must not be redialled with: that would send an
/// empty password and report the daemon's generic reject instead of the missing-credential
/// fault the operator actually has.
pub(crate) fn dial(target: &mut Target) -> Result<Attached, String> {
    match attach(target) {
        Ok(attached) => Ok(attached),
        Err(err) if err.challenged => {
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

/// The daemon's frames, read on a thread named `thread`.
///
/// A reader thread over the client's one line reader, rather than a read timeout on the
/// socket: a timeout mid-line would leave `read_line`'s partial bytes in an unspecified state,
/// while `read_loop` already caps every line and skips malformed ones. It is detached and dies
/// with this one-shot process.
pub(crate) fn listen(reader: BufReader<ControlStream>, thread: &str) -> mpsc::Receiver<Frame> {
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name(thread.into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();
    frames_rx
}

/// Dial `target`, send one read-only query, and hand back the frames that follow it.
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

/// The first frame `pick` answers for within `wait`, or `None` when none did.
///
/// **Everything `pick` passes on is ignored** — the attach snapshot, a TCP attach's served
/// backfill burst, live events and log lines all flow on this same connection, and none of
/// them is an answer. A silent daemon and one that closed the connection are the same verdict:
/// no answer came.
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

/// The diagnostic for a daemon that took the query and said nothing — which is also what an
/// **older** daemon produces, having decoded the query to `Command::Unknown` and ignored it.
pub(crate) fn silent(endpoint: &str) -> String {
    format!("the daemon at {endpoint} did not answer")
}
