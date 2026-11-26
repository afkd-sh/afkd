//! What moves a jail channel's frames: the [`JailLink`] that carries each as bytes, an
//! in-memory one, and the codec that turns a message into a frame and back.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::sync::lock;

/// One end of a channel that moves whole frames, each a message [`encode`] wrote, in the order
/// they were sent. Either end may be used from several threads at once.
pub(crate) trait JailLink: Send + Sync {
    /// Sends one frame.
    ///
    /// # Errors
    ///
    /// `Err` is why the far end cannot be reached: the link is closed or its other end is gone.
    fn send(&self, frame: &[u8]) -> Result<(), String>;

    /// Waits for the next frame, `None` once the link has ended: closed from the far end, with
    /// every frame sent before it received.
    fn recv(&self) -> Option<Vec<u8>>;

    /// Ends this end's sending, so the far end's [`recv`](Self::recv) gives `None` once it has
    /// read what was sent. A send after it fails. Closing twice is the same as once.
    fn close(&self);
}

/// An end of an in-memory [`JailLink`] pair.
#[derive(Debug)]
pub(crate) struct MemoryLink {
    /// Where this end's frames go; `None` once it is closed.
    tx: Mutex<Option<Sender<Vec<u8>>>>,
    /// Where the far end's frames arrive. Behind a lock because a receiver is not `Sync`.
    rx: Mutex<Receiver<Vec<u8>>>,
}

impl MemoryLink {
    /// Two connected ends: what one sends, the other receives.
    #[must_use]
    pub(crate) fn pair() -> (Self, Self) {
        let (a_tx, b_rx) = channel();
        let (b_tx, a_rx) = channel();
        (
            Self {
                tx: Mutex::new(Some(a_tx)),
                rx: Mutex::new(a_rx),
            },
            Self {
                tx: Mutex::new(Some(b_tx)),
                rx: Mutex::new(b_rx),
            },
        )
    }
}

impl JailLink for MemoryLink {
    fn send(&self, frame: &[u8]) -> Result<(), String> {
        match &*lock(&self.tx) {
            None => Err("the link is closed".to_owned()),
            Some(tx) => tx
                .send(frame.to_vec())
                .map_err(|_| "the far end of the link is gone".to_owned()),
        }
    }

    fn recv(&self) -> Option<Vec<u8>> {
        lock(&self.rx).recv().ok()
    }

    fn close(&self) {
        lock(&self.tx).take();
    }
}

/// The frame that carries `message`: its JSON. A message of the set always encodes; one that
/// cannot gives an empty frame, which the far end refuses as outside the set.
#[must_use]
pub(crate) fn encode(message: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec(message).unwrap_or_default()
}

/// The message `frame` carries, read as `std:json` reads a document: all of it, with no limit
/// on how deep a value nests, since a value of the language nests to a depth of its own.
///
/// # Errors
///
/// `Err` is why `frame` is not one `T`: bytes that are no JSON, JSON that is no message of the
/// set, or anything after the message.
pub(crate) fn decode<T: DeserializeOwned>(frame: &[u8]) -> Result<T, String> {
    let mut reader = serde_json::Deserializer::from_slice(frame);
    reader.disable_recursion_limit();
    let message = T::deserialize(&mut reader).map_err(|err| err.to_string())?;
    reader.end().map_err(|err| err.to_string())?;
    Ok(message)
}
