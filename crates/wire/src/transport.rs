//! The stream both transports share and the line framing both ends write: a daemon and its
//! clients read and write one [`ControlStream`], whichever socket carries it, and frame each
//! message as one `\n`-terminated [`crate::proto`] line.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::proto;

/// A live connection over either transport, so the handshake, register and mux body is
/// written once and both clients dial through it. An enum rather than `dyn`, so
/// `try_clone` and the read-timeout stay inherent.
#[derive(Debug)]
pub enum ControlStream {
    /// A connection over the per-home control socket.
    Uds(UnixStream),
    /// A connection over the daemon's TCP endpoint.
    Tcp(TcpStream),
}

impl ControlStream {
    /// Clones the socket handle for the writer half; the reader keeps the original.
    ///
    /// # Errors
    ///
    /// Returns the socket's own error when its handle cannot be duplicated.
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Uds(s) => s.try_clone().map(Self::Uds),
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
        }
    }

    /// Sets or clears the read timeout, on either transport.
    ///
    /// # Errors
    ///
    /// Returns the socket's own error when the option cannot be set.
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Uds(s) => s.set_read_timeout(dur),
            Self::Tcp(s) => s.set_read_timeout(dur),
        }
    }
}

impl Read for ControlStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Uds(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for ControlStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Uds(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Uds(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

/// Frames `msg` as one `\n`-terminated wire line.
#[must_use]
pub fn framed<T: Serialize>(msg: &T) -> Arc<str> {
    format!("{}\n", proto::to_line(msg)).into()
}

/// Writes `msg` as one flushed JSONL line.
///
/// # Errors
///
/// Returns the writer's error when the line cannot be written or flushed.
pub fn write_frame<W: Write, T: Serialize>(mut w: W, msg: &T) -> io::Result<()> {
    w.write_all(proto::to_line(msg).as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}
