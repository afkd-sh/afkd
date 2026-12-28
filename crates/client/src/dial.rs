//! The dial every one-shot CLI verb shares: resolve the endpoint as `afk top` does, connect
//! with the single password prompt, and read frames until an answer or a deadline. A verb is a
//! one-shot client, which the daemon sends no snapshot; only the few that read the whole
//! service list attach in full.

use std::io::BufReader;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use afkd_wire::endpoint::with_default_port;
use afkd_wire::proto::{Command, Frame};
use afkd_wire::transport::{write_frame, ControlStream};

use crate::top::{
    attach, connect, prompt_password, read_loop, AttachError, AttachFault, Attached, Connected,
    Target,
};

/// The TCP endpoint the operator named as `host`. The port is defaulted here, so the dial and
/// every message name the same `host:port`. It carries no password yet: [`dial`] asks for one
/// if the daemon wants it.
pub(crate) fn named(host: &str) -> Target {
    Target::Tcp {
        addr: with_default_port(host).into_owned(),
        password: None,
    }
}

/// The TCP endpoint [`named`] by `target`, or `None` for the local daemon.
pub(crate) fn remote(target: Option<String>) -> Option<Target> {
    target.map(|host| named(&host))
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

#[cfg(test)]
mod tests {
    use afkd_wire::endpoint::DEFAULT_TOP_PORT;

    use super::*;

    #[test]
    fn a_named_host_is_dialled_over_tcp_and_no_name_is_the_local_daemon() {
        assert!(remote(None).is_none(), "no name is the local daemon");

        for (spelling, expected) in [
            ("orion", format!("orion:{DEFAULT_TOP_PORT}")),
            ("orion:9000", "orion:9000".to_owned()),
            ("::1", format!("[::1]:{DEFAULT_TOP_PORT}")),
            ("[::1]:9000", "[::1]:9000".to_owned()),
        ] {
            let target = remote(Some(spelling.to_owned()));
            assert!(
                matches!(
                    &target,
                    Some(Target::Tcp { addr, password: None }) if *addr == expected
                ),
                "{spelling} dials {expected} with no password"
            );
        }
    }
}
