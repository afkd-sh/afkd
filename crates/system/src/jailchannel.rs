//! The jail channel over a Unix socket: [`SocketLink`], a [`JailLink`] that moves length-bounded
//! frames over a [`UnixStream`], with the file descriptors a frame carries passed as
//! `SCM_RIGHTS`, and [`send_fd`] and [`recv_fd`], the one-fd form of the same passing that a
//! launcher uses before it execs.
//!
//! A frame is a 4-byte big-endian length, then that many bytes. The descriptors ride with the
//! first bytes of the frame, its header, so the receiver has them when it has the frame's length.
//! A frame over [`MAX_FRAME`] is refused by the sender and ends the link at the receiver, which
//! reads no body it has not agreed to.

use std::io::{self, Read};
use std::mem::{size_of, zeroed};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use afkd_engine::jail::link::{Frame, JailLink};
use afkd_engine::sync::lock;

/// The most file descriptors one frame carries.
pub const MAX_FDS: usize = 4;

/// The longest frame a link carries, in bytes: 64 MiB.
pub const MAX_FRAME: usize = 64 << 20;

/// Bytes of a frame's length header.
const HEADER: usize = 4;

/// The most fds `sendmsg` will put in one message, which is more than [`MAX_FDS`] so that a test
/// can send one too many. `recvmsg` sizes its control space for [`MAX_FDS`] alone, and
/// `MSG_CTRUNC` is how a message of too many is detected.
const CONTROL_FDS: usize = 8;

/// Room for one `SCM_RIGHTS` control message of [`CONTROL_FDS`] fds, aligned as `cmsghdr` is.
type ControlBuffer = [u64; 8];

/// One end of a [`JailLink`] over a Unix socket.
#[derive(Debug)]
pub struct SocketLink {
    stream: UnixStream,
    /// The longest frame this end sends or reads.
    limit: usize,
    /// Held while one frame is written, so frames do not interleave.
    sending: Mutex<()>,
    /// Held while one frame is read.
    receiving: Mutex<()>,
    /// Whether [`close`](JailLink::close) was called.
    closed: AtomicBool,
}

impl SocketLink {
    /// A link over `stream`, which carries frames up to [`MAX_FRAME`].
    #[must_use]
    pub fn new(stream: UnixStream) -> Self {
        Self::bounded(stream, MAX_FRAME)
    }

    /// A link over `stream` that carries frames up to `limit` bytes.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_limit(stream: UnixStream, limit: usize) -> Self {
        Self::bounded(stream, limit)
    }

    fn bounded(stream: UnixStream, limit: usize) -> Self {
        Self {
            stream,
            limit,
            sending: Mutex::new(()),
            receiving: Mutex::new(()),
            closed: AtomicBool::new(false),
        }
    }

    /// Ends the link both ways: the far end reads the end of the stream, and so does this end.
    fn end(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Writes the header and `bytes` as one frame, `fds` with the first chunk. On failure gives
    /// how many bytes of the frame were written, with why.
    fn write_frame(
        &self,
        header: [u8; HEADER],
        bytes: &[u8],
        mut fds: &[RawFd],
    ) -> Result<(), (usize, io::Error)> {
        let total = HEADER + bytes.len();
        let mut sent = 0;
        while sent < total {
            let parts = if sent < HEADER {
                [&header[sent..], bytes]
            } else {
                [&bytes[sent - HEADER..], &[]]
            };
            match sendmsg(self.stream.as_raw_fd(), parts, fds) {
                Ok(0) => return Err((sent, io::ErrorKind::WriteZero.into())),
                Ok(wrote) => sent += wrote,
                Err(err) => return Err((sent, err)),
            }
            fds = &[];
        }
        Ok(())
    }

    /// Reads one frame, or `None` at the end of the stream before any of it. `Err` is why the
    /// link must end: a frame that is cut short or over the bound, or whose fds were cut.
    fn read_frame(&self) -> Result<Option<Frame>, String> {
        let mut header = [0u8; HEADER];
        let first = recvmsg(self.stream.as_raw_fd(), &mut header)
            .map_err(|err| format!("the far end cannot be read: {err}"))?;
        if first.read == 0 {
            return Ok(None);
        }
        if first.cut {
            return Err("the far end sent more descriptors than a frame carries".to_owned());
        }
        let mut reader = &self.stream;
        reader
            .read_exact(&mut header[first.read..])
            .map_err(|err| format!("the stream ended inside a frame's header: {err}"))?;
        let length = u32::from_be_bytes(header) as usize;
        if length > self.limit {
            return Err(format!(
                "the far end sent a frame of {length} bytes, over the {} the link carries",
                self.limit
            ));
        }
        let mut body = vec![0u8; length];
        reader
            .read_exact(&mut body)
            .map_err(|err| format!("the stream ended inside a frame: {err}"))?;
        Ok(Some(Frame {
            bytes: body,
            fds: first.fds,
        }))
    }
}

impl JailLink for SocketLink {
    fn send_fds(&self, bytes: &[u8], fds: Vec<OwnedFd>) -> Result<(), String> {
        if bytes.len() > self.limit {
            return Err(format!(
                "a frame of {} bytes is over the {} the link carries",
                bytes.len(),
                self.limit
            ));
        }
        if fds.len() > MAX_FDS {
            return Err(format!(
                "a frame of {} descriptors is over the {MAX_FDS} a frame carries",
                fds.len()
            ));
        }
        let header = u32::try_from(bytes.len())
            .map_err(|_| "the frame is too long for its header".to_owned())?
            .to_be_bytes();
        let _sending = lock(&self.sending);
        if self.closed.load(Ordering::Acquire) {
            return Err("the link is closed".to_owned());
        }
        // The descriptors are this end's until the call ends; dropping them closes its copies.
        let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        self.write_frame(header, bytes, &raw)
            .map_err(|(written, err)| {
                if written > 0 {
                    // Half a frame went out, so the far end cannot be read in step again.
                    self.end();
                }
                format!("the far end of the link cannot be reached: {err}")
            })
    }

    fn recv(&self) -> Option<Frame> {
        let _receiving = lock(&self.receiving);
        if let Ok(frame) = self.read_frame() {
            frame
        } else {
            self.end();
            None
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Write);
    }
}

/// Sends `fd` over the Unix socket `socket` as one `SCM_RIGHTS` message, with one data byte.
/// Async-signal-safe: the message is built on the stack.
///
/// # Errors
///
/// `Err` is why the socket did not take it.
pub fn send_fd(socket: RawFd, fd: RawFd) -> io::Result<()> {
    sendmsg(socket, [&[0u8][..], &[]], &[fd]).map(|_| ())
}

/// The fd the far end sent over `socket` with [`send_fd`].
///
/// # Errors
///
/// `Err` is why there is none: the socket ended or failed, or the message held no fd.
pub fn recv_fd(socket: &UnixStream) -> io::Result<OwnedFd> {
    let mut byte = [0u8];
    let received = recvmsg(socket.as_raw_fd(), &mut byte)?;
    if received.read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the child sent nothing",
        ));
    }
    received
        .fds
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("the child sent no fd"))
}

/// What one `recvmsg` read.
struct Received {
    /// The bytes read; 0 at the end of the stream.
    read: usize,
    /// The descriptors that came with them.
    fds: Vec<OwnedFd>,
    /// Whether the control message did not fit, so descriptors were lost.
    cut: bool,
}

/// One `sendmsg` of `parts` in order over `socket`, with `fds` as one `SCM_RIGHTS` message, at
/// most [`CONTROL_FDS`] of them. Gives the bytes the socket took. It builds its message on the
/// stack and allocates nothing, so it is async-signal-safe, and retries an interrupted call.
#[cfg_attr(
    target_env = "musl",
    expect(
        trivial_numeric_casts,
        reason = "musl's msghdr counts in socklen_t, glibc's in size_t"
    )
)]
fn sendmsg(socket: RawFd, parts: [&[u8]; 2], fds: &[RawFd]) -> io::Result<usize> {
    if fds.len() > CONTROL_FDS {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut iov = parts.map(|part| libc::iovec {
        iov_base: part.as_ptr().cast_mut().cast(),
        iov_len: part.len(),
    });
    let mut control: ControlBuffer = [0; 8];
    // SAFETY: an all-zero `msghdr` is an empty message, filled in below.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = iov.as_mut_ptr();
    message.msg_iovlen = 2;
    if !fds.is_empty() {
        let payload = size_of_val(fds) as u32;
        message.msg_control = control.as_mut_ptr().cast();
        // SAFETY: `CMSG_SPACE` only computes a size.
        message.msg_controllen = unsafe { libc::CMSG_SPACE(payload) } as _;
        // SAFETY: the control buffer holds one `cmsghdr` and up to `CONTROL_FDS` fds, as
        // `CMSG_SPACE` measured, so the first header and its data are inside it.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(payload) as _;
            for (at, fd) in fds.iter().enumerate() {
                libc::CMSG_DATA(header)
                    .cast::<RawFd>()
                    .add(at)
                    .write_unaligned(*fd);
            }
        }
    }
    loop {
        // SAFETY: the message and every buffer it points at are live for the call.
        let sent = unsafe { libc::sendmsg(socket, &raw const message, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// One `recvmsg` into `buf` from `socket`, collecting the descriptors that arrive with it, at
/// most [`MAX_FDS`], each close-on-exec. Retries an interrupted call.
#[expect(
    trivial_numeric_casts,
    reason = "a message's lengths are size_t on glibc and socklen_t on musl, so one of the \
              casts below that name a type is trivial on each"
)]
fn recvmsg(socket: RawFd, buf: &mut [u8]) -> io::Result<Received> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut control: ControlBuffer = [0; 8];
    // SAFETY: an all-zero `msghdr` is an empty message, filled in below.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: `CMSG_SPACE` only computes a size, which the buffer holds.
    message.msg_controllen =
        unsafe { libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) } as _;
    let read = loop {
        // SAFETY: the message and every buffer it points at are live for the call.
        let got = unsafe { libc::recvmsg(socket, &raw mut message, libc::MSG_CMSG_CLOEXEC) };
        if got >= 0 {
            break got as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    let mut fds = Vec::new();
    // SAFETY: `recvmsg` filled the control buffer; each header it holds is inside it, and so is
    // the data its length names. Each fd read is the kernel's, new to this process, so it is
    // owned from here.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let payload = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for at in 0..payload / size_of::<RawFd>() {
                    let fd = libc::CMSG_DATA(header)
                        .cast::<RawFd>()
                        .add(at)
                        .read_unaligned();
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }
    Ok(Received {
        read,
        fds,
        cut: message.msg_flags & libc::MSG_CTRUNC != 0,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::Arc;

    use super::*;

    /// Two connected links that carry frames up to `limit`.
    fn pair(limit: usize) -> (SocketLink, SocketLink) {
        let (a, b) = UnixStream::pair().expect("a socketpair");
        (
            SocketLink::with_limit(a, limit),
            SocketLink::with_limit(b, limit),
        )
    }

    /// A pipe's read end and its write end.
    fn pipe() -> (std::fs::File, OwnedFd) {
        let (read, write) = io::pipe().expect("a pipe");
        (
            std::fs::File::from(OwnedFd::from(read)),
            OwnedFd::from(write),
        )
    }

    /// Writes `text` through `fd` and closes it.
    fn write_through(fd: OwnedFd, text: &str) {
        std::fs::File::from(fd)
            .write_all(text.as_bytes())
            .expect("the fd writes");
    }

    /// What a pipe's read end holds once every write end is closed.
    fn drained(mut read: std::fs::File) -> String {
        let mut text = String::new();
        read.read_to_string(&mut text).expect("the pipe reads");
        text
    }

    #[test]
    fn frames_arrive_in_order_both_ways_an_empty_one_and_one_at_the_limit_included() {
        let (a, b) = pair(1024);
        let full = vec![7u8; 1024];
        a.send(b"one").unwrap();
        a.send(b"").unwrap();
        a.send(&full).unwrap();
        b.send(b"back").unwrap();
        assert_eq!(b.recv().unwrap().bytes, b"one");
        let empty = b.recv().unwrap();
        assert!(empty.bytes.is_empty() && empty.fds.is_empty());
        assert_eq!(b.recv().unwrap().bytes, full);
        assert_eq!(a.recv().unwrap().bytes, b"back");
    }

    #[test]
    fn frames_sent_from_eight_threads_each_arrive_whole() {
        let (a, b) = pair(MAX_FRAME);
        let a = Arc::new(a);
        let senders: Vec<_> = (0u8..8)
            .map(|n| {
                let a = Arc::clone(&a);
                // Longer than the socket's buffer, so each takes several writes.
                std::thread::spawn(move || a.send(&vec![n; 600_000 + usize::from(n)]).unwrap())
            })
            .collect();
        let mut seen = Vec::new();
        for _ in 0..8 {
            let frame = b.recv().expect("a frame").bytes;
            let n = frame[0];
            assert_eq!(frame.len(), 600_000 + usize::from(n));
            assert!(
                frame.iter().all(|&byte| byte == n),
                "frame {n} arrived whole"
            );
            seen.push(n);
        }
        for sender in senders {
            sender.join().unwrap();
        }
        seen.sort_unstable();
        assert_eq!(seen, (0u8..8).collect::<Vec<_>>());
    }

    #[test]
    fn a_frame_over_the_limit_is_refused_and_writes_nothing() {
        let (a, b) = pair(16);
        let err = a.send(&[0u8; 17]).unwrap_err();
        assert!(err.contains("16"), "the bound is named: {err}");
        a.send(b"fits").unwrap();
        assert_eq!(b.recv().unwrap().bytes, b"fits");
    }

    #[test]
    fn a_header_over_the_limit_ends_the_link() {
        let (a, raw) = UnixStream::pair().expect("a socketpair");
        let link = SocketLink::with_limit(a, 16);
        (&raw).write_all(&17u32.to_be_bytes()).unwrap();
        assert!(link.recv().is_none());
        assert!(link.send(b"late").is_err(), "the link has ended");
        let mut rest = Vec::new();
        assert_eq!(
            (&raw).read_to_end(&mut rest).unwrap(),
            0,
            "the far end sees it end"
        );
    }

    #[test]
    fn an_end_of_stream_mid_frame_ends_the_link_and_a_clean_one_gives_none() {
        let (a, raw) = UnixStream::pair().expect("a socketpair");
        let link = SocketLink::with_limit(a, 16);
        (&raw).write_all(&10u32.to_be_bytes()).unwrap();
        (&raw).write_all(b"abc").unwrap();
        drop(raw);
        assert!(link.recv().is_none(), "ten bytes were promised, three came");

        let (a, raw) = UnixStream::pair().expect("a socketpair");
        let link = SocketLink::with_limit(a, 16);
        (&raw).write_all(&1u32.to_be_bytes()).unwrap();
        (&raw).write_all(b"x").unwrap();
        drop(raw);
        assert_eq!(link.recv().unwrap().bytes, b"x");
        assert!(link.recv().is_none(), "nothing more");
    }

    #[test]
    fn more_descriptors_than_a_frame_carries_end_the_link() {
        let (a, raw) = UnixStream::pair().expect("a socketpair");
        let link = SocketLink::with_limit(a, 16);
        let (_read, write) = pipe();
        let fds = [write.as_raw_fd(); MAX_FDS + 1];
        sendmsg(raw.as_raw_fd(), [&0u32.to_be_bytes()[..], &[]], &fds).unwrap();
        assert!(link.recv().is_none(), "the control message did not fit");
    }

    #[test]
    fn descriptors_ride_with_a_frame_and_work_on_the_far_end() {
        let (a, b) = pair(1024);
        let (read, write) = pipe();
        a.send_fds(b"with a pipe", vec![write]).unwrap();
        a.send(b"without").unwrap();
        let frame = b.recv().unwrap();
        assert_eq!(frame.bytes, b"with a pipe");
        let [fd] = <[OwnedFd; 1]>::try_from(frame.fds).expect("one fd");
        write_through(fd, "through");
        assert_eq!(drained(read), "through");
        assert!(b.recv().unwrap().fds.is_empty());
    }

    #[test]
    fn max_fds_descriptors_are_passed_and_one_more_is_refused() {
        let (a, b) = pair(1024);
        let (reads, writes): (Vec<_>, Vec<_>) = (0..MAX_FDS).map(|_| pipe()).unzip();
        a.send_fds(b"four", writes).unwrap();
        let frame = b.recv().unwrap();
        assert_eq!(frame.fds.len(), MAX_FDS);
        for (n, fd) in frame.fds.into_iter().enumerate() {
            write_through(fd, &n.to_string());
        }
        let heard: Vec<_> = reads.into_iter().map(drained).collect();
        assert_eq!(heard, ["0", "1", "2", "3"]);

        let extra: Vec<_> = (0..=MAX_FDS).map(|_| pipe().1).collect();
        let err = a.send_fds(b"five", extra).unwrap_err();
        assert!(
            err.contains(&MAX_FDS.to_string()),
            "the bound is named: {err}"
        );
        a.send(b"next").unwrap();
        assert_eq!(
            b.recv().unwrap().bytes,
            b"next",
            "nothing of the refused frame was written"
        );
    }

    #[test]
    fn a_closed_link_sends_nothing_and_the_far_end_reads_what_came_before_its_end() {
        let (a, b) = pair(1024);
        a.send(b"last").unwrap();
        a.close();
        a.close();
        assert_eq!(a.send(b"late").unwrap_err(), "the link is closed");
        assert_eq!(b.recv().unwrap().bytes, b"last");
        assert!(b.recv().is_none(), "the far end sees it end");
        assert!(b.send(b"still open").is_ok(), "the other direction is open");
        assert_eq!(a.recv().unwrap().bytes, b"still open");
    }

    #[test]
    fn send_fd_and_recv_fd_move_one_descriptor() {
        let (ours, theirs) = UnixStream::pair().expect("a socketpair");
        let (read, write) = pipe();
        send_fd(theirs.as_raw_fd(), write.as_raw_fd()).unwrap();
        drop(write);
        let fd = recv_fd(&ours).unwrap();
        write_through(fd, "sent");
        assert_eq!(drained(read), "sent");
        drop(theirs);
        assert_eq!(
            recv_fd(&ours).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
