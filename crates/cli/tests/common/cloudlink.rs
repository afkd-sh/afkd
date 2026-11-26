//! A loopback stand-in for afkd's server as a joined daemon's link meets it: it completes the
//! WebSocket handshake on the link's path for the right bearer credential, recording the frames
//! each upgrade names ([`CloudLink::reads`]), sends each link the current assignment frame, pushes
//! every [`CloudLink::set`] to every open link and every [`CloudLink::push`] once to each, records
//! each text frame a machine sends, and can drop every link at once. On the same port it answers
//! the server's API, a join, a machine asking who it is, a leave, from routes a test sets
//! ([`CloudLink::route`]), through [`loopback`](super::loopback)'s router, so a machine joins at
//! the address its link then opens. It can refuse the machine's credential from then on
//! ([`CloudLink::remove`]), and stand for a server no one reaches ([`CloudLink::unreachable`]).
//! Plain `ws://`, since the daemon opens `ws://` for an `http://` server.

use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::loopback::{handle_conn, Captured, Router};

use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::Message;

/// The link's path on the server.
const LINK_PATH: &str = "/api/machine/link";

/// How often an open link looks for a new frame or a drop.
const TICK: Duration = Duration::from_millis(50);

/// What every link shares: the frame and its version, the one-off frames pushed so far, each
/// frame the machines sent, the frames each upgrade named, how many drops were asked for, and the
/// credential a link must present; the API's routes and the requests they answered; and whether
/// the credential is refused and whether no one reaches the server.
struct Shared {
    frame: Mutex<(u64, String)>,
    pushed: Mutex<Vec<String>>,
    frames: Mutex<Vec<String>>,
    reads: Mutex<Vec<Option<String>>>,
    drops: AtomicU64,
    upgrades: AtomicUsize,
    credential: String,
    stopped: AtomicBool,
    router: Mutex<Router>,
    requests: Mutex<Vec<Captured>>,
    removed: AtomicBool,
    unreachable: AtomicBool,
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
            pushed: Mutex::new(Vec::new()),
            frames: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
            drops: AtomicU64::new(0),
            upgrades: AtomicUsize::new(0),
            credential: credential.to_owned(),
            stopped: AtomicBool::new(false),
            router: Mutex::new(Router::default()),
            requests: Mutex::new(Vec::new()),
            removed: AtomicBool::new(false),
            unreachable: AtomicBool::new(false),
        });
        let base = format!("http://127.0.0.1:{port}");
        {
            let shared = Arc::clone(&shared);
            let base = base.clone();
            thread::spawn(move || {
                for tcp in listener.incoming() {
                    if shared.stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(tcp) = tcp else { continue };
                    let shared = Arc::clone(&shared);
                    let base = base.clone();
                    thread::spawn(move || serve(tcp, &shared, &base));
                }
            });
        }
        Self { base, shared }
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

    /// Sends `frame` once to every open link, after its assignment, as the server sends a call;
    /// a link opened later is not sent it.
    pub(crate) fn push(&self, frame: &str) {
        self.shared
            .pushed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(frame.to_owned());
    }

    /// Drops every open link without a close, as a lost connection does.
    pub(crate) fn drop_links(&self) {
        self.shared.drops.fetch_add(1, Ordering::SeqCst);
    }

    /// Each text frame a machine sent so far, oldest first, across every link.
    pub(crate) fn frames(&self) -> Vec<String> {
        self.shared
            .frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Each report of its problems a machine sent so far, `{"problems":[…]}`, oldest first.
    pub(crate) fn problems(&self) -> Vec<serde_json::Value> {
        self.frames_of("problems")
    }

    /// Each lines frame a machine sent so far, `{"instances":…}`, oldest first.
    pub(crate) fn lines(&self) -> Vec<serde_json::Value> {
        self.frames_of("instances")
    }

    /// Each plugins frame a machine sent so far, `{"plugins":…}`, oldest first.
    pub(crate) fn plugins(&self) -> Vec<serde_json::Value> {
        self.frames_of("plugins")
    }

    /// Each capacities frame a machine sent so far, `{"capacities":…}`, oldest first.
    pub(crate) fn capacities(&self) -> Vec<serde_json::Value> {
        self.frames_of("capacities")
    }

    /// Each answer a machine sent so far, `{"answer":…}`, oldest first.
    pub(crate) fn answers(&self) -> Vec<serde_json::Value> {
        self.frames_of("answer")
    }

    /// The `afkd-reads` header of each link's upgrade so far, the frames it reads beside its
    /// assignment, `None` for an upgrade that named none, oldest first.
    pub(crate) fn reads(&self) -> Vec<Option<String>> {
        self.shared
            .reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Each frame sent so far that holds `key`, parsed.
    fn frames_of(&self, key: &str) -> Vec<serde_json::Value> {
        self.frames()
            .iter()
            .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .filter(|frame| frame.get(key).is_some())
            .collect()
    }

    /// How many links were opened so far.
    pub(crate) fn upgrades(&self) -> usize {
        self.shared.upgrades.load(Ordering::SeqCst)
    }

    /// Answers the API's `method path` with `status` and `body` from now on, `{{BASE}}` in it
    /// filled with the stand-in's base URL.
    pub(crate) fn route(&self, method: &str, path: &str, status: u16, body: &str) {
        self.shared
            .router
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(method, path, status, body);
    }

    /// Each request the API was sent so far, oldest first.
    pub(crate) fn requests(&self) -> Vec<Captured> {
        self.shared
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Refuses the machine's credential from now on, as a server does once the machine is
    /// removed: every open link drops, and a new one is refused `401` before its upgrade. The
    /// API's answer to a machine asking who it is is the test's to set.
    pub(crate) fn remove(&self) {
        self.shared.removed.store(true, Ordering::SeqCst);
        self.drop_links();
    }

    /// While `unreachable`, every connection is dropped unanswered, as a server no one reaches
    /// is, every open link with it.
    pub(crate) fn unreachable(&self, unreachable: bool) {
        self.shared.unreachable.store(unreachable, Ordering::SeqCst);
        if unreachable {
            self.drop_links();
        }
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

/// Serves one connection: a request of the API, answered from the routes, or the link's
/// handshake, then the frame and every change until a drop. A connection to a stand-in no one
/// reaches is dropped unread.
fn serve(tcp: TcpStream, shared: &Shared, base: &str) {
    if shared.unreachable.load(Ordering::SeqCst) {
        return;
    }
    match asks_for_the_link(&tcp) {
        Some(true) => link(tcp, shared),
        Some(false) => {
            let _ = tcp.set_read_timeout(None);
            let router = shared.router.lock().unwrap_or_else(PoisonError::into_inner);
            handle_conn(tcp, &router, &shared.requests, base);
        }
        None => {}
    }
}

/// Whether the request waiting on `tcp` asks to upgrade to the link, read without taking it off
/// the socket, so the handshake or the API reads it whole after; `None` when no whole request
/// head comes within two seconds.
fn asks_for_the_link(tcp: &TcpStream) -> Option<bool> {
    tcp.set_read_timeout(Some(TICK)).ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut head = [0u8; 8192];
    loop {
        let read = match tcp.peek(&mut head) {
            Ok(read) => read,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                0
            }
            Err(_) => return None,
        };
        let seen = &head[..read];
        if let Some(end) = seen.windows(4).position(|window| window == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&seen[..end]).to_ascii_lowercase();
            let path = text
                .lines()
                .next()
                .and_then(|line| line.split(' ').nth(1))
                .and_then(|target| target.split('?').next());
            return Some(path == Some(LINK_PATH) && text.contains("upgrade: websocket"));
        }
        if read == head.len() || Instant::now() > deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Serves the link on `tcp`: the handshake, then the frame, every change and every frame pushed
/// from now on, until a drop.
fn link(tcp: TcpStream, shared: &Shared) {
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback answers with its own error response"
    )]
    let check = |request: &Request, response: Response| {
        let bearer = format!("Bearer {}", shared.credential);
        let authorized = !shared.removed.load(Ordering::SeqCst)
            && request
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
        let reads = request
            .headers()
            .get("afkd-reads")
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        shared
            .reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reads);
        Ok(response)
    };
    let Ok(mut socket) = tungstenite::accept_hdr(tcp, check) else {
        return;
    };
    shared.upgrades.fetch_add(1, Ordering::SeqCst);
    let drops = shared.drops.load(Ordering::SeqCst);
    let _ = socket.get_ref().set_read_timeout(Some(TICK));
    let mut sent = None;
    // Only what is pushed after the link opened is its own to send.
    let mut pushed = shared
        .pushed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len();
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
        let due: Vec<String> = shared
            .pushed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(pushed..)
            .map_or_default(<[String]>::to_vec);
        for frame in due {
            if socket.send(Message::text(frame)).is_err() {
                return;
            }
            pushed += 1;
        }
        match socket.read() {
            Ok(Message::Text(text)) => shared
                .frames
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
