//! A loopback stand-in for afkd's server as a joined daemon's link meets it: it completes the
//! WebSocket handshake on the link's path for the right bearer credential, sends each link the
//! current assignment frame, pushes every [`CloudLink::set`] to every open link, records each
//! text frame a machine sends, and can drop every link at once. Plain `ws://`, since the daemon
//! opens `ws://` for an `http://` server.
// A `tests/common` module is compiled into every integration-test binary in the crate, and only
// the link's e2e uses this one, so the others read it as dead.
#![allow(dead_code, reason = "each test binary uses only part of this module")]

use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::Message;

/// The link's path on the server.
const LINK_PATH: &str = "/api/machine/link";

/// How often an open link looks for a new frame or a drop.
const TICK: Duration = Duration::from_millis(50);

/// What every link shares: the frame and its version, what the machines sent, how many drops were
/// asked for, and the credential a link must present.
struct Shared {
    frame: Mutex<(u64, String)>,
    reports: Mutex<Vec<String>>,
    drops: AtomicU64,
    upgrades: AtomicUsize,
    credential: String,
    stopped: AtomicBool,
}

/// A running stand-in. Dropping it stops taking links.
pub(crate) struct CloudLink {
    base: String,
    shared: Arc<Shared>,
}

impl CloudLink {
    /// Starts a stand-in that takes links presenting `credential` and sends each `frame`.
    pub(crate) fn start(credential: &str, frame: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stand-in");
        let port = listener
            .local_addr()
            .expect("the stand-in's address")
            .port();
        let shared = Arc::new(Shared {
            frame: Mutex::new((0, frame.to_owned())),
            reports: Mutex::new(Vec::new()),
            drops: AtomicU64::new(0),
            upgrades: AtomicUsize::new(0),
            credential: credential.to_owned(),
            stopped: AtomicBool::new(false),
        });
        {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                for tcp in listener.incoming() {
                    if shared.stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(tcp) = tcp else { continue };
                    let shared = Arc::clone(&shared);
                    thread::spawn(move || serve(tcp, &shared));
                }
            });
        }
        Self {
            base: format!("http://127.0.0.1:{port}"),
            shared,
        }
    }

    /// The server's base URL, as a credential file names it.
    pub(crate) fn base_url(&self) -> &str {
        &self.base
    }

    /// Makes `frame` the assignment, pushed at once to every open link.
    pub(crate) fn set(&self, frame: &str) {
        let mut held = self
            .shared
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *held = (held.0 + 1, frame.to_owned());
    }

    /// Drops every open link without a close, as a lost connection does.
    pub(crate) fn drop_links(&self) {
        self.shared.drops.fetch_add(1, Ordering::SeqCst);
    }

    /// Each text frame a machine sent so far, oldest first, across every link.
    pub(crate) fn reports(&self) -> Vec<String> {
        self.shared
            .reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How many links were opened so far.
    pub(crate) fn upgrades(&self) -> usize {
        self.shared.upgrades.load(Ordering::SeqCst)
    }
}

impl Drop for CloudLink {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.drop_links();
        // Wake the accept loop so it sees the stop.
        let _ = TcpStream::connect(self.base.trim_start_matches("http://"));
    }
}

/// Serves one connection: the handshake, then the frame and every change until a drop.
fn serve(tcp: TcpStream, shared: &Shared) {
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback answers with its own error response"
    )]
    let check = |request: &Request, response: Response| {
        let bearer = format!("Bearer {}", shared.credential);
        let authorized = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some(bearer.as_str());
        if request.uri().path() != LINK_PATH {
            return Err(refusal(StatusCode::NOT_FOUND));
        }
        if !authorized {
            return Err(refusal(StatusCode::UNAUTHORIZED));
        }
        Ok(response)
    };
    let Ok(mut socket) = tungstenite::accept_hdr(tcp, check) else {
        return;
    };
    shared.upgrades.fetch_add(1, Ordering::SeqCst);
    let drops = shared.drops.load(Ordering::SeqCst);
    let _ = socket.get_ref().set_read_timeout(Some(TICK));
    let mut sent = None;
    loop {
        if shared.drops.load(Ordering::SeqCst) != drops {
            return;
        }
        let (version, frame) = shared
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if sent != Some(version) {
            if socket.send(Message::text(frame)).is_err() {
                return;
            }
            sent = Some(version);
        }
        match socket.read() {
            Ok(Message::Text(text)) => shared
                .reports
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(text.as_str().to_owned()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    }
}

/// An HTTP refusal of the handshake with `status`.
fn refusal(status: StatusCode) -> ErrorResponse {
    let mut response = ErrorResponse::new(None);
    *response.status_mut() = status;
    response
}
