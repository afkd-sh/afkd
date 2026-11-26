//! The jail's end of a channel: [`JailClient`] reads the daemon's [`Start`], sends the jail's
//! events and requests, and runs a reader thread that hands each reply to the request waiting
//! for it and each stop to the [`StopMirror`].

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use super::link::{decode, encode, Frame, JailLink};
use super::wire::{Ask, Done, Down, Event, Reply, Start, StopKind, Up};
use crate::sync::{lock, StopToken};

/// Why a request fails once the link has ended.
pub(super) const LOST: &str = "the link to the daemon is lost";

/// The requests that wait for a reply, by id, where each is answered; `None` once the link has
/// ended, so a request made after that fails at once.
type Pending = Mutex<Option<HashMap<u64, Sender<Answer>>>>;

/// A reply with the file descriptors its frame carried.
type Answer = (Reply, Vec<OwnedFd>);

/// A stop token the daemon's [`Down::Stop`] flips, at the level the daemon's stop reached.
#[derive(Debug, Clone, Default)]
pub(crate) struct StopMirror {
    token: StopToken,
}

impl StopMirror {
    /// A mirror that only the daemon's stop flips.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "a jail's mirror is born of its scope's stop; only tests mirror the daemon's alone"
        )
    )]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A mirror born a linked child of `parent`, so it flips when `parent` does as well.
    #[must_use]
    pub(crate) fn child_of(parent: &StopToken) -> Self {
        Self {
            token: parent.child(),
        }
    }

    /// Flips the mirror as far as the daemon's stop reached: a wind-down winds it down, an
    /// abandon cancels it.
    pub(crate) fn flip(&self, kind: StopKind) {
        match kind {
            StopKind::WindDown => self.token.wind_down(),
            StopKind::Abandon => self.token.stop(),
        }
    }
}

/// The jail's end of a channel to its daemon: it sends events and requests, and gets each
/// request's reply from the thread that reads the link. Either may be used from several threads
/// at once.
pub(crate) struct JailClient {
    link: Arc<dyn JailLink>,
    /// The id of the next request, from 1.
    next: AtomicU64,
    pending: Arc<Pending>,
    mirror: StopMirror,
}

impl std::fmt::Debug for JailClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JailClient")
            .field("next", &self.next)
            .field("stop", &self.mirror.token)
            .finish_non_exhaustive()
    }
}

impl JailClient {
    /// Reads the daemon's first frame off `link` and starts the thread that reads the rest,
    /// which flips `mirror` on each stop the daemon tells of. Gives the client with what the
    /// daemon started it with.
    ///
    /// # Errors
    ///
    /// `Err` is why the jail cannot run: the link ended before the daemon sent its start, the
    /// first frame is no message of the set or no [`Down::Start`], or the reader thread could
    /// not be started.
    pub(crate) fn connect(
        link: Arc<dyn JailLink>,
        mirror: StopMirror,
    ) -> Result<(Arc<Self>, Start), String> {
        let Some(frame) = link.recv() else {
            return Err("the link ended before the daemon sent the start".to_owned());
        };
        let start = match decode(&frame.bytes) {
            Ok(Down::Start(start)) => *start,
            Ok(_) => return Err("the first frame from the daemon is not a start".to_owned()),
            Err(why) => return Err(format!("a frame outside the set: {why}")),
        };
        let pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let reader_link = Arc::clone(&link);
        let reader_pending = Arc::clone(&pending);
        let reader_mirror = mirror.clone();
        std::thread::Builder::new()
            .name("jail-reader".to_owned())
            .spawn(move || read(&*reader_link, &reader_pending, &reader_mirror))
            .map_err(|why| format!("the jail's reader cannot start: {why}"))?;
        let client = Self {
            link,
            next: AtomicU64::new(1),
            pending,
            mirror,
        };
        Ok((Arc::new(client), start))
    }

    /// Sends the daemon `event`. Best-effort: one the link cannot take is dropped.
    pub(crate) fn event(&self, event: Event) {
        let _ = self.link.send(&encode(&Up::Event(event)));
    }

    /// Sends the daemon `ask` and waits for its reply.
    ///
    /// # Errors
    ///
    /// `Err` is why there is no reply: the link ended, before the request or while it waited,
    /// or the daemon cannot be reached.
    pub(crate) fn ask(&self, ask: Ask) -> Result<Reply, String> {
        self.ask_fds(ask).map(|(reply, _fds)| reply)
    }

    /// Sends the daemon `ask` and waits for its reply, with the file descriptors that came with
    /// it.
    ///
    /// # Errors
    ///
    /// As [`ask`](Self::ask).
    pub(crate) fn ask_fds(&self, ask: Ask) -> Result<Answer, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = mpsc::channel();
        {
            let mut pending = lock(&self.pending);
            let Some(open) = pending.as_mut() else {
                return Err(LOST.to_owned());
            };
            open.insert(id, answer);
        }
        if let Err(why) = self.link.send(&encode(&Up::Ask { id, ask })) {
            if let Some(pending) = lock(&self.pending).as_mut() {
                pending.remove(&id);
            }
            return Err(why);
        }
        answered.recv().map_err(|_| LOST.to_owned())
    }

    /// Sends the daemon how the run ended, the last frame.
    ///
    /// # Errors
    ///
    /// `Err` is why the daemon cannot be reached.
    pub(crate) fn done(&self, done: Done) -> Result<(), String> {
        self.link.send(&encode(&Up::Done(Box::new(done))))
    }

    /// The stop the daemon's stop is mirrored on.
    #[must_use]
    pub(crate) fn stop(&self) -> &StopToken {
        &self.mirror.token
    }
}

/// Reads `link` until it ends or a frame falls outside the set, handing each reply to the
/// request waiting on its id and flipping `mirror` on each stop. Then fails every request still
/// waiting, and cancels `mirror`: a jail whose daemon is gone stops at its next statement.
fn read(link: &dyn JailLink, pending: &Pending, mirror: &StopMirror) {
    while let Some(Frame { bytes, fds }) = link.recv() {
        match decode(&bytes) {
            Ok(Down::Reply { id, reply }) => {
                let waiting = lock(pending).as_mut().and_then(|open| open.remove(&id));
                // A reply no one waits for is dropped, with its descriptors.
                if let Some(waiting) = waiting {
                    let _ = waiting.send((reply, fds));
                }
            }
            Ok(Down::Stop(kind)) => mirror.flip(kind),
            Ok(Down::Start(_)) | Err(_) => break,
        }
    }
    // Dropping the senders fails each request that waits for one.
    lock(pending).take();
    mirror.flip(StopKind::Abandon);
}
