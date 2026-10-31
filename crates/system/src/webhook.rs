//! The real [`WebhookSource`] adapter: one shared inbound HTTP doorbell over a hand-rolled
//! blocking accept loop (ADR-0055), the only place afkd binds an inbound socket. It
//! authenticates each request and rings the matching id's doorbell with the request, its
//! id redacted and its body capped at [`MAX_BODY`]; the engine owns the run policy.
//!
//! The id is the secret of a capability URL, matched in constant time; a non-match is a
//! uniform `404`, and the body is read before the id is matched, so neither the answer nor
//! its timing is an id oracle. Each id retains only its latest request and a one-deep
//! ring, so a burst during an hours-long run costs one request and runs once.
//!
//! The loop is hand-rolled so it can bound what a library would not: each connection gets
//! one [`REQUEST_READ_TIMEOUT`] budget for its whole life, so a dribbling peer is evicted;
//! only a gone listener ends the loop, so `EMFILE` at the fd ceiling just backs off; and
//! [`WebhookServer::death`] reports a thread that vanished without a word. The socket binds
//! lazily on the first delivery wait, never under `validate`, and a bind failure or a dead
//! endpoint faults the service rather than leave it looking armed.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nix::libc;

use afkd_engine::secret::ct_eq;
use afkd_engine::sync::{lock, read_lock, write_lock, StopToken, STOP_POLL};
use afkd_engine::webhooksource::{DeliveryOutcome, WebhookRequest, WebhookSource};

/// The largest request body accepted, 64 KiB. An over-cap `Content-Length` is refused
/// `413` before the id is matched, so the cap is no id oracle either.
const MAX_BODY: usize = 64 * 1024;

/// The largest request head read, 16 KiB. Over it earns the same uniform `404` as a
/// wrong id, so an oversized id is indistinguishable from a wrong one.
const MAX_HEAD: usize = 16 * 1024;

/// How long one connection has, in total, to deliver its head and declared body. A
/// whole-connection deadline, re-armed with the remaining time before every read, so a
/// peer dribbling a byte at a time is still evicted at it. A real head is sub-millisecond
/// on loopback, so 2s is generous for a forge and prompt for a slowloris.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// One id's route: its shared [`Doorbell`] and how many live registrations hold the id. A
/// cold reload rebuilds every trigger before deciding which builds to keep, so an id is
/// briefly held twice; the entry lives until its last holder drops, so a throwaway build
/// can neither evict the running trigger nor take the id out of the table.
struct Route {
    /// Rings [`Doorbell::rx`], a one-deep channel, so a pending ring is the whole backlog.
    tx: SyncSender<()>,
    /// Shared with every live registration of this id.
    bell: Arc<Doorbell>,
    holders: usize,
}

/// What one id retains between its requests and the run they start: the latest request
/// and the receiving end of its one-deep ring. [`dispatch`] writes the request before it
/// rings, and a full channel means a ring is already pending, so a ring never outruns its
/// request and no request is stranded. A wake that finds `latest` empty is spurious.
struct Doorbell {
    /// The request of the latest authenticated delivery not yet taken.
    latest: Mutex<Option<WebhookRequest>>,
    /// The ring, behind a `Mutex` so the handle is `Sync`.
    rx: Mutex<Receiver<()>>,
}

/// The shared id → route table: the registry writes it and the accept thread reads it.
type Routes = Arc<RwLock<HashMap<String, Route>>>;

/// The process-shared webhook registry: the id routing table plus the lazily bound accept
/// loop, one per address.
pub struct WebhookRegistry {
    /// The address the shared server binds, as `listen` names it.
    addr: SocketAddr,
    /// The id → route table, matched constant-time by the accept thread.
    routes: Routes,
    /// The bound server, built on first arm and rebuilt if the endpoint dies. A failed bind
    /// is not cached, so the restart after the fault gets a fresh attempt.
    server: Mutex<Option<Arc<WebhookServer>>>,
}

impl std::fmt::Debug for WebhookRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookRegistry")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl WebhookRegistry {
    /// A registry that will bind `addr` on its first arm; nothing binds now, so `validate`
    /// stays socket-free.
    #[must_use]
    pub fn new(addr: SocketAddr) -> Arc<Self> {
        Arc::new(Self {
            addr,
            routes: Arc::new(RwLock::new(HashMap::new())),
            server: Mutex::new(None),
        })
    }

    /// Registers `id` and returns the [`WebhookSource`] a webhook trigger blocks on, joining an
    /// existing route rather than replacing it (see [`Route`]). The handle releases its hold
    /// on drop.
    pub fn register(self: &Arc<Self>, id: &str) -> Box<dyn WebhookSource + Send + Sync> {
        let bell = {
            let mut routes = write_lock(&self.routes);
            let route = routes.entry(id.to_owned()).or_insert_with(|| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                Route {
                    tx,
                    bell: Arc::new(Doorbell {
                        latest: Mutex::new(None),
                        rx: Mutex::new(rx),
                    }),
                    holders: 0,
                }
            });
            route.holders += 1;
            Arc::clone(&route.bell)
        };
        Box::new(WebhookRegistration {
            id: id.to_owned(),
            bell,
            registry: Arc::clone(self),
        })
    }

    /// Releases one hold on `id`, removing it from the table only when the last holder drops.
    fn unregister(&self, id: &str) {
        let mut routes = write_lock(&self.routes);
        if let Some(route) = routes.get_mut(id) {
            route.holders = route.holders.saturating_sub(1);
            if route.holders == 0 {
                routes.remove(id);
            }
        }
    }

    /// Builds once and returns the shared server, or why it cannot be built. A dead server is
    /// discarded and rebound; the loop drops its listener before it records the death, so a
    /// rebind never races an open listening fd.
    fn arm(&self) -> Result<Arc<WebhookServer>, String> {
        let mut held = lock(&self.server);
        if held.as_ref().is_some_and(|server| server.death().is_some()) {
            *held = None;
        }
        if let Some(server) = held.as_ref() {
            return Ok(Arc::clone(server));
        }
        let server = Arc::new(WebhookServer::bind(self.addr, Arc::clone(&self.routes))?);
        *held = Some(Arc::clone(&server));
        Ok(server)
    }
}

/// A registration bound to one id on the shared server, the [`WebhookSource`] a trigger
/// blocks on.
pub(crate) struct WebhookRegistration {
    id: String,
    /// This id's doorbell, shared with any sibling registration.
    bell: Arc<Doorbell>,
    registry: Arc<WebhookRegistry>,
}

impl WebhookRegistration {
    /// The `Failed` outcome for an endpoint that has gone, as one standalone sentence.
    fn lost(&self, cause: &str) -> DeliveryOutcome {
        DeliveryOutcome::Failed(format!(
            "webhook: the endpoint on {} stopped: {cause}",
            self.registry.addr
        ))
    }
}

impl WebhookSource for WebhookRegistration {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        // Bind on the first call; a bind that fails faults this service, since a door that
        // never opened must not leave it reading `armed`.
        let server = match self.registry.arm() {
            Ok(server) => server,
            Err(e) => {
                return DeliveryOutcome::Failed(format!(
                    "webhook: cannot bind {}: {e}",
                    self.registry.addr
                ))
            }
        };
        loop {
            if stop.is_stopped() {
                return DeliveryOutcome::Interrupted;
            }
            // Contended only when two armed triggers share one id; back off rather than block,
            // so a wait never parks past `stop`.
            let rx = match self.bell.rx.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            let Some(rx) = rx else {
                if let Some(cause) = server.death() {
                    return self.lost(&cause);
                }
                stop.wait_timeout(STOP_POLL);
                continue;
            };
            // Wake every STOP_POLL to re-check stop and the endpoint's liveness.
            match rx.recv_timeout(STOP_POLL) {
                // A burst left one ring and its last request; an empty slot is a spurious ring.
                Ok(()) => {
                    if let Some(request) = lock(&self.bell.latest).take() {
                        return DeliveryOutcome::Delivered(request);
                    }
                }
                // Only ask about liveness when quiet, so a delivery that landed just before the
                // endpoint died is still delivered.
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(cause) = server.death() {
                        return self.lost(&cause);
                    }
                }
                // The server dropped its sender: drain like a stop.
                Err(RecvTimeoutError::Disconnected) => return DeliveryOutcome::Interrupted,
            }
        }
    }
}

impl Drop for WebhookRegistration {
    fn drop(&mut self) {
        self.registry.unregister(&self.id);
    }
}

/// A listener the [`accept_loop`] accepts from, so a test can script accept errors.
trait AcceptConn {
    /// Accepts one connection, or the accept error.
    fn accept_conn(&self) -> io::Result<TcpStream>;
}

/// The production listener, already non-blocking, so a blocking `accept` cannot park the
/// thread past a shutdown.
impl AcceptConn for TcpListener {
    fn accept_conn(&self) -> io::Result<TcpStream> {
        self.accept().map(|(stream, _)| stream)
    }
}

/// Whether an `accept` error ends the loop: only a listener that is gone, since losing the
/// doorbell for good is worse than a 50ms retry. Reads the errno because `ENOBUFS` shares
/// its `ErrorKind` with the fatal ones. A twin of the control plane's, since `afkd-app`
/// depends on this crate and not the reverse.
fn accept_is_fatal(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP | libc::EFAULT)
    )
}

/// The bound listener and its accept thread; dropping it stops and joins the loop.
struct WebhookServer {
    /// Flipped to stop the accept loop; the loop polls it every `STOP_POLL`.
    stop: Arc<AtomicBool>,
    /// Why the accept loop stopped, written just before it exits, after the listener is gone.
    death: Arc<Mutex<Option<String>>>,
    /// How many connection handlers are live, an fd gauge as well as a thread gauge.
    #[cfg(test)]
    live: Arc<AtomicUsize>,
    /// The accept thread handle, joined on [`Self::shutdown`]/drop.
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WebhookServer {
    /// Binds `addr` and spawns the accept thread; a bind or spawn failure is returned as a
    /// string so the registry can fault the services, never crash the supervisor.
    fn bind(addr: SocketAddr, routes: Routes) -> Result<Self, String> {
        let listener = TcpListener::bind(addr).map_err(|e| e.to_string())?;
        // Non-blocking, so the stop flag is honoured between accepts.
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Self::from_listener(listener, routes, REQUEST_READ_TIMEOUT)
    }

    /// Spawns the accept thread over an already-bound listener, each connection served under
    /// `budget`, so a test can hand in a listener it holds or a scripted one.
    fn from_listener<L>(listener: L, routes: Routes, budget: Duration) -> Result<Self, String>
    where
        L: AcceptConn + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let death = Arc::new(Mutex::new(None));
        let live = Arc::new(AtomicUsize::new(0));
        let (loop_stop, loop_death, loop_live) =
            (Arc::clone(&stop), Arc::clone(&death), Arc::clone(&live));
        let handle = std::thread::Builder::new()
            .name("afkd-webhook".into())
            .spawn(move || {
                accept_loop(
                    listener,
                    &routes,
                    &loop_stop,
                    budget,
                    &loop_live,
                    &loop_death,
                );
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            death,
            #[cfg(test)]
            live,
            handle: Mutex::new(Some(handle)),
        })
    }

    /// `None` while serving, `Some(cause)` once gone, including an accept thread that vanished
    /// without recording a cause, so liveness never depends on a clean exit. A deliberate stop
    /// is not a death.
    fn death(&self) -> Option<String> {
        if self.stop.load(Ordering::SeqCst) {
            return None;
        }
        let handle = lock(&self.handle);
        // Taken by `shutdown`: a stop already joined the loop.
        let handle = handle.as_ref()?;
        if let Some(cause) = lock(&self.death).clone() {
            return Some(cause);
        }
        handle
            .is_finished()
            .then(|| "the accept loop stopped unexpectedly".to_owned())
    }

    /// Stops the accept loop (flips the flag, then joins the thread). Idempotent.
    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = lock(&self.handle).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The accept loop: hand each connection to a detached handler, waking every `STOP_POLL`
/// for the stop flag. Nothing here may panic. Only a gone listener ends it; any other
/// error backs off and keeps accepting, the pending connection waiting in the backlog.
/// The exit drops the listener before recording the cause.
fn accept_loop<L: AcceptConn>(
    listener: L,
    routes: &Routes,
    stop: &AtomicBool,
    budget: Duration,
    live: &Arc<AtomicUsize>,
    death: &Mutex<Option<String>>,
) {
    let cause = loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept_conn() {
            Ok(stream) => {
                let routes = Arc::clone(routes);
                // Counted on the accept thread, from the moment the fd exists; a failed spawn
                // drops the closure, closing the fd and the count together.
                let gauge = ConnGauge::hold(Arc::clone(live));
                let _ = std::thread::Builder::new()
                    .name("afkd-webhook-conn".into())
                    .spawn(move || {
                        let _gauge = gauge;
                        serve_connection(stream, &routes, budget);
                    });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(STOP_POLL),
            Err(e) if accept_is_fatal(&e) => break e.to_string(),
            // Everything else is transient.
            Err(_) => std::thread::sleep(STOP_POLL),
        }
    };
    drop(listener);
    *lock(death) = Some(cause);
}

/// Holds one connection's slot on the live gauge. Declared before the stream is
/// consumed, so the fd closes before the count falls.
struct ConnGauge(Arc<AtomicUsize>);

impl ConnGauge {
    fn hold(live: Arc<AtomicUsize>) -> Self {
        live.fetch_add(1, Ordering::SeqCst);
        Self(live)
    }
}

impl Drop for ConnGauge {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The single deadline one connection is served under, re-armed before every read and
/// before the response.
struct Deadline {
    at: Instant,
}

impl Deadline {
    fn new(budget: Duration) -> Self {
        Self {
            at: Instant::now() + budget,
        }
    }

    /// What is left of the budget, or `None` once it is spent.
    fn remaining(&self) -> Option<Duration> {
        self.at
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Arms `stream`'s read timeout with what is left, reporting whether there was any.
    fn arm_read(&self, stream: &TcpStream) -> bool {
        self.remaining()
            .is_some_and(|left| stream.set_read_timeout(Some(left)).is_ok())
    }

    /// The same for the write half, so a peer that never drains cannot park a handler.
    fn arm_write(&self, stream: &TcpStream) -> bool {
        self.remaining()
            .is_some_and(|left| stream.set_write_timeout(Some(left)).is_ok())
    }
}

/// Serves one connection: reads its head and body under `budget`, answers, and closes. One
/// request per connection, which makes the budget bound its whole life.
fn serve_connection(stream: TcpStream, routes: &Routes, budget: Duration) {
    // Linux does not inherit `O_NONBLOCK` across `accept`, but do not depend on it.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let deadline = Deadline::new(budget);
    let mut reader = BufReader::new(stream);
    // A head that never completes gets no response: that silence is the eviction.
    let Some(head) = read_head(&mut reader, &deadline) else {
        return;
    };
    let status = match head {
        // A body that never completes is the same eviction.
        Head::Complete(lines) => match classify(&lines, &mut reader, &deadline, routes) {
            Some(status) => status,
            None => return,
        },
        Head::Rejected => 404,
    };
    let mut stream = reader.into_inner();
    if !deadline.arm_write(&stream) || write_status(&mut stream, status).is_err() {
        return;
    }
    lingering_close(stream, &deadline);
}

/// A request head, as far as it needs to be understood.
enum Head {
    /// The request line and its headers, `\r\n` stripped, blank terminator dropped.
    Complete(Vec<String>),
    /// Over [`MAX_HEAD`] or with no request line: the uniform `404`, not a silent close.
    Rejected,
}

/// How one head line ended.
enum LineRead {
    /// A complete `\n`-terminated line was appended.
    Line,
    /// The peer stopped speaking: EOF, a reset, or the budget ran out.
    Gone,
    /// The head crossed [`MAX_HEAD`] without ending.
    TooLong,
}

/// Reads the request head: lines until the blank one, never past [`MAX_HEAD`] bytes and
/// never past the connection's deadline. `None` means the peer never finished it.
fn read_head(reader: &mut BufReader<TcpStream>, deadline: &Deadline) -> Option<Head> {
    let mut lines: Vec<String> = Vec::new();
    let mut raw: Vec<u8> = Vec::new();
    loop {
        let start = raw.len();
        match read_head_line(reader, deadline, &mut raw) {
            LineRead::Line => {}
            LineRead::Gone => return None,
            LineRead::TooLong => return Some(Head::Rejected),
        }
        let line = String::from_utf8_lossy(&raw[start..])
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if line.is_empty() {
            // A head that is only the blank line has no request line.
            return Some(if lines.is_empty() {
                Head::Rejected
            } else {
                Head::Complete(lines)
            });
        }
        lines.push(line);
    }
}

/// Appends one `\n`-terminated line to `raw`, re-arming the read timeout with the
/// remaining budget before every fill. `read_until` would re-serve the same timeout to
/// each internal read, so a byte every `timeout - ε` would never expire it.
fn read_head_line(
    reader: &mut BufReader<TcpStream>,
    deadline: &Deadline,
    raw: &mut Vec<u8>,
) -> LineRead {
    loop {
        if !fill(reader, deadline) {
            return LineRead::Gone;
        }
        let available = reader.buffer();
        let (take, complete) = match available.iter().position(|byte| *byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        raw.extend_from_slice(&available[..take]);
        reader.consume(take);
        if raw.len() > MAX_HEAD {
            return LineRead::TooLong;
        }
        if complete {
            return LineRead::Line;
        }
    }
}

/// Fills `reader`'s buffer, re-arming the read timeout with the remaining budget and
/// retrying an interrupted read. `false` on a spent budget, a failed read or EOF, which
/// are all the same eviction.
fn fill(reader: &mut BufReader<TcpStream>, deadline: &Deadline) -> bool {
    loop {
        if !deadline.arm_read(reader.get_ref()) {
            return false;
        }
        match reader.fill_buf() {
            Ok(available) => return !available.is_empty(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// What a request's `Content-Length` says about its body.
enum Length {
    /// Within [`MAX_BODY`]: this many bytes, 0 when absent.
    Bounded(usize),
    /// Over [`MAX_BODY`]: a `413`, decided before the id is looked at.
    Over,
    /// Present but not a number: a body that cannot be measured cannot be bounded.
    Unparseable,
}

/// The declared body length's verdict; names match case-insensitively and the first
/// `Content-Length` decides.
fn content_length(headers: &[String]) -> Length {
    for header in headers {
        let Some((name, value)) = header.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("content-length") {
            continue;
        }
        return match value.trim().parse::<usize>() {
            Ok(len) if len > MAX_BODY => Length::Over,
            Ok(len) => Length::Bounded(len),
            Err(_) => Length::Unparseable,
        };
    }
    Length::Bounded(0)
}

/// Authenticates one request and decides its status, reading its body from `reader`. A
/// `POST`/`GET` to `/hook/<id>` whose id matches rings that doorbell and answers `200`;
/// anything else is a uniform `404`, and an oversize body a `413` before the id is matched.
/// The body is read before the id is matched, so waiting on it says nothing about the id.
/// `None` when the peer stopped before its body was complete.
fn classify(
    head: &[String],
    reader: &mut BufReader<TcpStream>,
    deadline: &Deadline,
    routes: &Routes,
) -> Option<u16> {
    let Some((request_line, headers)) = head.split_first() else {
        return Some(404);
    };
    let length = match content_length(headers) {
        Length::Over => return Some(413),
        Length::Unparseable => return Some(404),
        Length::Bounded(length) => length,
    };
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Some(404);
    };
    if !matches!(method, "GET" | "POST") {
        return Some(404);
    }
    // Nothing is percent-decoded: the id is matched exactly as sent.
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let Some(candidate) = path.strip_prefix("/hook/").filter(|id| !id.is_empty()) else {
        return Some(404);
    };
    let body = read_body(reader, deadline, length)?;
    let request = WebhookRequest {
        method: method.to_owned(),
        path: query.map_or_else(|| "/hook/***".to_owned(), |q| format!("/hook/***?{q}")),
        body: String::from_utf8_lossy(&body).into_owned(),
        headers: header_map(headers),
    };
    Some(if dispatch(routes, candidate, request) {
        200
    } else {
        404
    })
}

/// Reads exactly `length` body bytes under the remaining budget, as the head is read;
/// `None` when the peer stopped short.
fn read_body(
    reader: &mut BufReader<TcpStream>,
    deadline: &Deadline,
    length: usize,
) -> Option<Vec<u8>> {
    let mut body = Vec::with_capacity(length);
    while body.len() < length {
        if !fill(reader, deadline) {
            return None;
        }
        let available = reader.buffer();
        let take = available.len().min(length - body.len());
        body.extend_from_slice(&available[..take]);
        reader.consume(take);
    }
    Some(body)
}

/// The request's headers by lower-cased name, each value trimmed, repeats joined with
/// `", "` in order; a line with no `:` is skipped.
fn header_map(headers: &[String]) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for header in headers {
        let Some((name, value)) = header.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        map.entry(name)
            .and_modify(|joined| {
                joined.push_str(", ");
                joined.push_str(value);
            })
            .or_insert_with(|| value.to_owned());
    }
    map
}

/// Writes the whole response with `Connection: close`: one request per connection.
fn write_status(stream: &mut TcpStream, status: u16) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        413 => "Payload Too Large",
        _ => "Not Found",
    };
    stream.write_all(
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )?;
    stream.flush()
}

/// Closes the connection as nginx and Apache do: shuts the write half, then discards what
/// still arrives until EOF, [`MAX_BODY`] or the deadline. Closing with unread data makes
/// Linux send an RST that destroys the response just written, for exactly the forge
/// posting a body. The discard comes after the response, so none of it reaches a decision.
#[expect(
    clippy::needless_pass_by_value,
    reason = "closing takes the stream: the socket closes when the discard drops it"
)]
fn lingering_close(stream: TcpStream, deadline: &Deadline) {
    let _ = stream.shutdown(Shutdown::Write);
    let mut scratch = [0u8; 4096];
    let mut discarded = 0usize;
    while discarded < MAX_BODY {
        if !deadline.arm_read(&stream) {
            return;
        }
        match (&stream).read(&mut scratch) {
            Ok(0) | Err(_) => return,
            Ok(read) => discarded += read,
        }
    }
}

/// Ring the doorbell of the registered id that matches `candidate`, by [`ct_eq`] rather
/// than a map lookup so a near-miss leaks nothing through timing. The request replaces any
/// the id still holds; a pending ring is the ring for it.
fn dispatch(routes: &Routes, candidate: &str, request: WebhookRequest) -> bool {
    let map = read_lock(routes);
    for (id, route) in map.iter() {
        if ct_eq(id.as_bytes(), candidate.as_bytes()) {
            *lock(&route.bell.latest) = Some(request);
            // A gone receiver is harmless: the id would have been unregistered.
            return match route.tx.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => true,
                Err(TrySendError::Disconnected(())) => false,
            };
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::BufRead;

    impl WebhookRegistry {
        /// Stops the shared accept thread (flips its flag and joins it). Idempotent — a registry
        /// that never armed has no server to stop.
        fn shutdown(&self) {
            if let Some(server) = lock(&self.server).as_ref() {
                server.shutdown();
            }
        }
    }

    impl WebhookServer {
        /// How many connection handlers are live — each holds one thread and one socket, so
        /// this is the number an eviction has to bring back to its baseline.
        fn live_connections(&self) -> usize {
            self.live.load(Ordering::SeqCst)
        }
    }

    /// A scripted `accept`: one result per call, so the loop can be driven over the exact
    /// error sequence an fd ceiling produces with no real fd pressure — and over the
    /// vendor's old failure mode, a step that panics the accept thread outright.
    ///
    /// An exhausted script answers `WouldBlock` (an idle listener), **not** a fatal errno:
    /// a mis-scripted test then simply serves nothing and ends on `shutdown`, rather than
    /// recording a death that would race the assertion it was written for.
    struct ScriptedListener {
        script: Mutex<VecDeque<ScriptedAccept>>,
    }

    /// One scripted accept.
    enum ScriptedAccept {
        /// Hands the loop this connection — the server half of a real loopback pair whose
        /// client half the test keeps.
        Conn(TcpStream),
        /// Fails with this errno.
        Err(i32),
        /// Panics, reproducing the `unwrap`-on-`try_clone` the vendored server took at
        /// `EMFILE`: the loop never gets to record anything.
        Panic,
        /// An idle window: sleep, then answer `WouldBlock` as a quiet listener does. Lets a
        /// test get a registration provably *blocked* on a live endpoint before the next
        /// step kills it.
        Idle(Duration),
    }

    impl ScriptedListener {
        fn new(script: Vec<ScriptedAccept>) -> Self {
            Self {
                script: Mutex::new(script.into()),
            }
        }
    }

    impl AcceptConn for ScriptedListener {
        fn accept_conn(&self) -> io::Result<TcpStream> {
            match lock(&self.script).pop_front() {
                Some(ScriptedAccept::Conn(stream)) => Ok(stream),
                Some(ScriptedAccept::Err(errno)) => Err(io::Error::from_raw_os_error(errno)),
                Some(ScriptedAccept::Panic) => panic!("the accept thread died mid-accept"),
                Some(ScriptedAccept::Idle(window)) => {
                    std::thread::sleep(window);
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                }
                None => Err(io::Error::from(io::ErrorKind::WouldBlock)),
            }
        }
    }

    /// A connected loopback pair as `(the half the loop accepts, the half the test writes)`.
    /// The listening socket is dropped once both halves exist, so no port is held.
    fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (server, client)
    }

    /// The eviction tests' budget: short enough that a 20-peer burst is evicted in well
    /// under a second, long enough that a loopback request head never races it.
    const TEST_BUDGET: Duration = Duration::from_millis(200);

    /// A bound registry on an ephemeral loopback port, **already armed** over the very
    /// listener that grabbed the port, with `ids` registered. Returns the registry, its
    /// live server, the bound address, and the per-id sources.
    ///
    /// The listener is bound once and moved *live* into the accept path (`arm_on`) — it is
    /// never dropped and re-bound. That closes two races a probe-and-drop shape has: a
    /// sibling test cannot steal the freed port before the registry re-binds it
    /// (bind-and-drop), and a POST cannot race an unbound socket, since the socket
    /// is listening the moment `bound` returns (no `sleep`-and-hope for a background arm).
    fn bound(ids: &[&str]) -> Bound {
        bound_under(ids, REQUEST_READ_TIMEOUT)
    }

    /// The same, served under an explicit read budget so an eviction is observable in
    /// milliseconds instead of the production two seconds.
    fn bound_under(ids: &[&str], budget: Duration) -> Bound {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let registry = WebhookRegistry::new(addr);
        let sources: Vec<_> = ids.iter().map(|id| registry.register(id)).collect();
        // Arm synchronously over the held listener: the port is bound throughout, so a
        // later `next_delivery → arm` reuses this server and never rebinds.
        let server = registry.arm_on(listener, budget);
        Bound {
            registry,
            server,
            addr,
            sources,
        }
    }

    /// An armed registry and everything a test needs to drive it.
    struct Bound {
        registry: Arc<WebhookRegistry>,
        server: Arc<WebhookServer>,
        addr: SocketAddr,
        sources: Vec<Box<dyn WebhookSource + Send + Sync>>,
    }

    impl Bound {
        /// The source registered for the `n`th id, taken out of the fixture.
        fn source(&mut self, n: usize) -> Box<dyn WebhookSource + Send + Sync> {
            self.sources.remove(n)
        }
    }

    impl WebhookRegistry {
        /// Installs a server built over a listener the test holds live (or a scripted one),
        /// filling the same `server` slot [`arm`](Self::arm) fills — so a later
        /// `next_delivery → arm` sees it present and reuses it (no rebind). Lets a test arm
        /// *synchronously* from a socket it never dropped, closing the bind-and-drop and
        /// sleep-and-hope windows at once.
        #[cfg(test)]
        fn arm_on<L>(&self, listener: L, budget: Duration) -> Arc<WebhookServer>
        where
            L: AcceptConn + Send + 'static,
        {
            let server = Arc::new(
                WebhookServer::from_listener(listener, Arc::clone(&self.routes), budget)
                    .expect("spawn the accept thread"),
            );
            *lock(&self.server) = Some(Arc::clone(&server));
            server
        }
    }

    /// Sends a raw `POST /hook/<id>` over a fresh TCP connection and returns the response
    /// status line (dependency-free, like a minimal test stub).
    fn post(addr: SocketAddr, path: &str) -> String {
        raw_request(
            addr,
            &format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"),
        )
    }

    /// Sends `raw` bytes and returns the first line of the response. Reads exactly that line,
    /// not to EOF: the endpoint lingers on the socket after responding (so a body still in
    /// flight cannot RST the answer away), and reading to EOF would sit out that linger on
    /// every request. The timeout stays as the backstop for a response that never comes.
    fn raw_request(addr: SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut status = String::new();
        let _ = BufReader::new(stream).read_line(&mut status);
        status.trim_end().to_owned()
    }

    /// Sends `raw` over an already-connected socket and returns the first response line.
    fn raw_on(stream: &TcpStream, raw: &str) -> String {
        (&*stream).write_all(raw.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut status = String::new();
        let _ = BufReader::new(stream).read_line(&mut status);
        status.trim_end().to_owned()
    }

    /// Blocks until the server closes `peer`, returning how long that took. Panics if the
    /// server *answers* instead: an incomplete head is evicted, never responded to. A close
    /// with bytes still in the receive queue arrives as an RST rather than a FIN, so a
    /// reset counts as a close too.
    fn wait_for_close(peer: &TcpStream, within: Duration) -> Duration {
        peer.set_read_timeout(Some(within)).unwrap();
        let started = Instant::now();
        let mut buf = [0u8; 128];
        match (&*peer).read(&mut buf) {
            Ok(0) => started.elapsed(),
            Ok(n) => panic!(
                "an incomplete request was answered: {:?}",
                String::from_utf8_lossy(&buf[..n])
            ),
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => started.elapsed(),
            Err(e) => panic!("the peer was never evicted ({e})"),
        }
    }

    /// Polls `ready` until it holds, or panics after `within` — the deterministic stand-in
    /// for a sleep on a cross-thread effect.
    fn wait_until(within: Duration, what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    /// Takes the next delivery on a background thread and gives up after `within`. Every
    /// dead-endpoint test goes through this: a registration that lost its liveness signal
    /// blocks **forever**, which would hang the suite rather than redden it — so the bound
    /// is what turns that regression into a failure.
    fn next_delivery_within(
        source: &Arc<Box<dyn WebhookSource + Send + Sync>>,
        stop: &StopToken,
        within: Duration,
    ) -> DeliveryOutcome {
        let (tx, rx) = std::sync::mpsc::channel();
        let source = Arc::clone(source);
        let stop = stop.clone();
        std::thread::spawn(move || {
            let _ = tx.send(source.next_delivery(&stop));
        });
        rx.recv_timeout(within)
            .expect("next_delivery must return, not block forever behind a dead endpoint")
    }

    /// Waits for the next delivery, returning whether it ran. `next_delivery` blocks
    /// (internally polling `stop` every `STOP_POLL`) until a terminal outcome — a `Delivered`
    /// (the awaited request) or an `Interrupted` (stop/disconnect) — so one call suffices.
    fn drain_for_run(source: &dyn WebhookSource, stop: &StopToken) -> bool {
        delivered(source, stop).is_some()
    }

    /// The request of the next delivery, or `None` when it did not run.
    fn delivered(source: &dyn WebhookSource, stop: &StopToken) -> Option<WebhookRequest> {
        match source.next_delivery(stop) {
            DeliveryOutcome::Delivered(request) => Some(request),
            _ => None,
        }
    }

    #[test]
    fn a_reload_rebuild_of_a_live_id_keeps_its_route_and_its_doorbell() {
        // The reload shape: `build_reload` constructs EVERY service's trigger (so the
        // running service's id is registered a second time) and then drops the builds it
        // does not hand the supervisor (an unchanged service). Neither half may disturb the
        // running registration: not the second `register` (evicting the live sender would
        // disconnect the running trigger) and not the drop (taking the id out of the table
        // would 404 every later request).
        let mut bound = bound(&["live-long-secret"]);
        let live = bound.source(0);
        let stop = StopToken::new();

        drop(bound.registry.register("live-long-secret"));

        let ran = std::thread::spawn({
            let stop = stop.clone();
            move || delivered(live.as_ref(), &stop)
        });
        let body = "{\"after\": \"reload ✓\"}";
        let status = raw_request(
            bound.addr,
            &format!(
                "POST /hook/live-long-secret HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(
            status.contains("200"),
            "the rebuilt-and-dropped id still routes, got {status:?}"
        );
        let request = ran.join().unwrap().expect("its live source still runs");
        assert_eq!(
            request.body, body,
            "and it carries the request, body intact"
        );

        stop.stop();
        bound.registry.shutdown();
    }

    #[test]
    fn the_route_goes_only_when_the_last_holder_drops() {
        // No armed source needed: a ring already pending is the ring for a later request, and
        // the doorbell lives in the `Route`, so a delivery is accepted (`200`) whenever *any*
        // holder is registered, read or not. That makes the refcount the only thing under
        // test here.
        let bound = bound(&["paired-long-secret"]);
        let second = bound.registry.register("paired-long-secret");

        drop(bound.sources); // one holder gone, the other still live: the id must still route
        assert!(post(bound.addr, "/hook/paired-long-secret").contains("200"));

        drop(second); // the last holder: the id leaves the table
        assert!(
            post(bound.addr, "/hook/paired-long-secret").contains("404"),
            "an id with no holders is indistinguishable from an unknown one"
        );
        bound.registry.shutdown();
    }

    #[test]
    fn a_half_sent_request_is_evicted_after_the_read_timeout() {
        // The audit's slowloris burst, in miniature: peers that connect and half-send a
        // request head, then hold their sockets open forever. Every one is closed inside
        // the budget, and the live-connection gauge — a thread AND an fd each — is back at
        // its baseline WHILE all twenty peers are still connected. That is what "the
        // daemon's thread and fd counts return to their baseline" means.
        let bound = bound_under(&["evict-long-secret"], TEST_BUDGET);
        let peers: Vec<TcpStream> = (0..20)
            .map(|_| {
                let mut peer = TcpStream::connect(bound.addr).unwrap();
                // A plausible head, stopped one blank line short of complete.
                peer.write_all(b"POST /hook/evict-long-secret HTTP/1.1\r\nHost: x\r\n")
                    .unwrap();
                peer.flush().unwrap();
                peer
            })
            .collect();
        wait_until(TEST_BUDGET * 5, "the burst to be accepted", || {
            bound.server.live_connections() == peers.len()
        });

        for peer in &peers {
            let waited = wait_for_close(peer, TEST_BUDGET * 20);
            assert!(
                waited < TEST_BUDGET * 10,
                "a half-sent request is evicted on the budget, not held ({waited:?})"
            );
        }
        wait_until(TEST_BUDGET * 10, "the connection gauge to fall", || {
            bound.server.live_connections() == 0
        });
        assert_eq!(
            bound.server.live_connections(),
            0,
            "no thread and no fd is left behind while all {} peers are STILL connected",
            peers.len()
        );

        drop(peers);
        bound.registry.shutdown();
    }

    #[test]
    fn a_dribbling_peer_is_evicted_on_the_whole_connection_budget() {
        // The adversarial input a per-read timeout would miss: a peer that never stops
        // sending, but never finishes the head either. Each byte resets a per-read timeout,
        // so only a deadline over the WHOLE connection evicts it — and it must be evicted
        // at that deadline, not at deadline × bytes.
        let bound = bound_under(&["dribble-long-secret"], TEST_BUDGET);
        let mut writer = TcpStream::connect(bound.addr).unwrap();
        writer
            .write_all(b"POST /hook/dribble-long-secret HTTP/1.1\r\n")
            .unwrap();
        writer.flush().unwrap();
        let reader = writer.try_clone().unwrap();
        // One header byte every quarter-budget, for twenty budgets' worth of dribble.
        let dribbler = std::thread::spawn(move || {
            for _ in 0..80 {
                if writer.write_all(b"X").is_err() || writer.flush().is_err() {
                    return;
                }
                std::thread::sleep(TEST_BUDGET / 4);
            }
        });

        let waited = wait_for_close(&reader, TEST_BUDGET * 20);
        assert!(
            waited < TEST_BUDGET * 4,
            "the dribbler is evicted on the whole-connection budget, not per read ({waited:?})"
        );
        dribbler.join().unwrap();
        bound.registry.shutdown();
    }

    #[test]
    fn accept_is_fatal_reads_the_errno_not_the_kind() {
        // Locked so nobody "simplifies" the classifier back to `kind()`: the fd/buffer-
        // pressure errnos that MUST be survived and the listener-is-gone errnos that must
        // end the loop are not separable by `ErrorKind` — ENOBUFS shares `Uncategorized`
        // with EBADF, ENOTSOCK and EFAULT (measured on rustc 1.99, where EMFILE/ENFILE
        // became `TooManyOpenFiles`), and the assert at the end measures that pair.
        for errno in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ECONNABORTED,
        ] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(!accept_is_fatal(&err), "errno {errno} must be transient");
        }
        for errno in [
            libc::EBADF,
            libc::EINVAL,
            libc::ENOTSOCK,
            libc::EOPNOTSUPP,
            libc::EFAULT,
        ] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(accept_is_fatal(&err), "errno {errno} must be fatal");
        }
        // An error carrying no errno at all is transient, not a reason to go deaf.
        assert!(!accept_is_fatal(&io::Error::other("no errno here")));
        assert_eq!(
            io::Error::from_raw_os_error(libc::ENOBUFS).kind(),
            io::Error::from_raw_os_error(libc::EBADF).kind(),
            "`kind()` cannot be the discriminator — that is the whole point of the errno read"
        );
    }

    #[test]
    fn an_emfile_does_not_end_the_loop_and_the_next_request_is_served() {
        // The headline: the fd ceiling the vendored server panicked on. Two `EMFILE`s and
        // then a real connection — the request written on the surviving pair answers 200
        // AND rings the doorbell, with no rebind and no restart.
        let (server_half, client_half) = loopback_pair();
        let registry = WebhookRegistry::new("127.0.0.1:1".parse().unwrap());
        let source = registry.register("survives-long-secret");
        let server = registry.arm_on(
            ScriptedListener::new(vec![
                ScriptedAccept::Err(libc::EMFILE),
                ScriptedAccept::Err(libc::EMFILE),
                ScriptedAccept::Conn(server_half),
            ]),
            TEST_BUDGET,
        );
        let stop = StopToken::new();

        let ran = std::thread::spawn({
            let stop = stop.clone();
            move || drain_for_run(source.as_ref(), &stop)
        });
        let status = raw_on(
            &client_half,
            "POST /hook/survives-long-secret HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(
            status.contains("200"),
            "after the pressure passes a correct POST is served, got {status:?}"
        );
        assert!(ran.join().unwrap(), "and it runs the service");
        assert_eq!(
            server.death(),
            None,
            "an EMFILE is a stumble, not the end of the endpoint"
        );

        stop.stop();
        registry.shutdown();
    }

    #[test]
    fn a_panicking_accept_thread_is_reported_dead() {
        // The vendored server's actual failure mode, reproduced at our own seam: the accept
        // thread dies mid-accept and records nothing. The liveness signal must NOT depend on
        // the loop exiting cleanly — a thread that vanished is a death too. (The panic's
        // message on the spawned thread is expected test output.)
        let registry = WebhookRegistry::new("127.0.0.1:1".parse().unwrap());
        let source = Arc::new(registry.register("panicky-long-secret"));
        let server = registry.arm_on(
            ScriptedListener::new(vec![
                ScriptedAccept::Idle(Duration::from_millis(200)),
                ScriptedAccept::Panic,
            ]),
            TEST_BUDGET,
        );
        let stop = StopToken::new();
        assert_eq!(server.death(), None, "the endpoint starts out alive");

        let outcome = next_delivery_within(&source, &stop, Duration::from_secs(5));
        let DeliveryOutcome::Failed(reason) = outcome else {
            panic!("a blocked registration must fault on a dead endpoint, got {outcome:?}");
        };
        assert!(
            reason.contains("the endpoint on 127.0.0.1:1 stopped"),
            "{reason:?}"
        );
        assert!(
            reason.contains("stopped unexpectedly"),
            "a loop that never spoke is still a death: {reason:?}"
        );
    }

    #[test]
    fn a_dead_endpoint_faults_a_blocked_registration() {
        // A listener that is genuinely gone: the loop ends, records why, and a registration
        // already blocked in `next_delivery` faults within a small multiple of STOP_POLL —
        // the service is parked `crashed` with the reason rather than left reading `armed`.
        let registry = WebhookRegistry::new("127.0.0.1:1".parse().unwrap());
        let source = Arc::new(registry.register("dead-long-secret"));
        // An idle window first, so the registration is provably armed and blocked on a LIVE
        // endpoint before the listener goes: without it `arm` can meet the death itself and
        // answer with a rebind rather than the loss this test is about.
        registry.arm_on(
            ScriptedListener::new(vec![
                ScriptedAccept::Idle(Duration::from_millis(200)),
                ScriptedAccept::Err(libc::EBADF),
            ]),
            TEST_BUDGET,
        );
        let stop = StopToken::new();

        let outcome = next_delivery_within(&source, &stop, Duration::from_secs(5));
        let DeliveryOutcome::Failed(reason) = outcome else {
            panic!("a dead endpoint must fault the service, got {outcome:?}");
        };
        assert!(
            reason.contains("webhook: the endpoint on 127.0.0.1:1 stopped:"),
            "the reason names the address: {reason:?}"
        );
        assert!(
            reason.contains("Bad file descriptor"),
            "and the OS error: {reason:?}"
        );
    }

    #[test]
    fn a_dead_endpoint_is_not_reused_on_the_next_arm() {
        // A dead server is discarded, not handed back: the next arm rebinds. Proven without
        // a port race by pointing the registry at an address a foreign listener HOLDS, so a
        // rebind can only fail — a `cannot bind` reason is therefore proof the dead server
        // was dropped and a fresh bind was attempted.
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        let registry = WebhookRegistry::new(addr);
        let source = Arc::new(registry.register("rebuilt-long-secret"));
        // An idle window first, so the registration is provably armed and blocked on a LIVE
        // endpoint before the listener goes: without it `arm` can meet the death itself and
        // answer with a rebind rather than the loss this test is about.
        registry.arm_on(
            ScriptedListener::new(vec![
                ScriptedAccept::Idle(Duration::from_millis(200)),
                ScriptedAccept::Err(libc::EBADF),
            ]),
            TEST_BUDGET,
        );
        let stop = StopToken::new();

        // Whichever call first observes the death, the thing that must never happen is the
        // dead server being handed back: a `cannot bind` can only come from a fresh bind
        // attempt, so seeing one is proof the dead server was discarded.
        let within = Duration::from_secs(5);
        let mut seen = Vec::new();
        for _ in 0..4 {
            let outcome = next_delivery_within(&source, &stop, within);
            let DeliveryOutcome::Failed(reason) = outcome else {
                panic!("a dead endpoint only ever fails, got {outcome:?}");
            };
            if reason.contains(&format!("webhook: cannot bind {addr}")) {
                drop(occupied);
                return;
            }
            seen.push(reason);
        }
        panic!("the dead server was handed back instead of rebound: {seen:?}");
    }

    #[test]
    fn a_failed_bind_faults_the_service_and_is_not_cached() {
        // Occupy a port and *hold it open*, then point a registry at the same address so
        // its real `arm` bind fails — this deliberately keeps the listener live (no
        // bind-and-drop race: the failure is the point). A bind that never happened must
        // fault the service, not drain it silently, and must not be cached: the restart
        // that follows the fault has to get a fresh attempt.
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        let registry = WebhookRegistry::new(addr);
        let source = registry.register("id-long-secret");
        let stop = StopToken::new();

        for attempt in 1..=2 {
            let outcome = source.next_delivery(&stop);
            let DeliveryOutcome::Failed(reason) = outcome else {
                panic!("attempt {attempt}: a failed bind must fault, got {outcome:?}");
            };
            assert!(
                reason.starts_with(&format!("webhook: cannot bind {addr}:")),
                "attempt {attempt}: {reason:?}"
            );
            assert!(
                reason.contains("in use"),
                "attempt {attempt} names the OS error: {reason:?}"
            );
        }
        assert!(
            lock(&registry.server).is_none(),
            "a failed bind is not cached — the restart retries"
        );
        drop(occupied);
    }

    #[test]
    fn a_wrong_or_oversized_target_is_a_uniform_404() {
        // The audit's own probe set, replayed as a table: every non-match answers the same
        // 404, so the endpoint is not an id-existence oracle — not for a near miss, not for
        // a length difference, not for a target so long it cannot even be read, and not for
        // a unicode or traversal-shaped path.
        const ID: &str = "b7c1f0a94e2d8c3b5a6f7e8d9c0b1a2f3e4d5c6b7a8998776655443322110ff2";
        let bound = bound(&[ID]);
        let same_length = format!("{}0", &ID[..ID.len() - 1]);
        let past_the_head_cap = "z".repeat(MAX_HEAD * 2);
        let probes: Vec<(&str, String)> = vec![
            (
                "a wrong id of the same length",
                format!("/hook/{same_length}"),
            ),
            ("a wrong id of a different length", "/hook/short".to_owned()),
            ("an empty id", "/hook/".to_owned()),
            ("the bare root", "/".to_owned()),
            (
                "an 8000-character id",
                format!("/hook/{}", "a".repeat(8000)),
            ),
            (
                "an id past the head cap",
                format!("/hook/{past_the_head_cap}"),
            ),
            ("a traversal-shaped path", format!("/hook/{ID}/../{ID}")),
            ("a unicode id", "/hook/日本語-秘密-ключ-🔑".to_owned()),
            (
                "a percent-encoded id",
                format!("/hook/{}", ID.replace('b', "%62")),
            ),
            ("a query-only target", format!("/hook/?id={ID}")),
        ];
        for (what, target) in &probes {
            let status = post(bound.addr, target);
            assert!(
                status.contains("404"),
                "{what} must be a uniform 404, got {status:?}"
            );
        }
        // …and a wrong method on the RIGHT id is the same 404.
        assert!(
            raw_request(
                bound.addr,
                &format!("DELETE /hook/{ID} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"),
            )
            .contains("404"),
            "a wrong method is a 404, not a 405"
        );
        // Zero runs: the registered source is still waiting, so a stop drains it.
        let mut bound = bound;
        let source = bound.source(0);
        let stop = StopToken::new();
        stop.stop();
        assert_eq!(
            source.next_delivery(&stop),
            DeliveryOutcome::Interrupted,
            "none of the probes rang the doorbell"
        );
        bound.registry.shutdown();
    }

    #[test]
    fn an_oversize_body_is_rejected_413_before_the_id_is_matched() {
        // The cap is decided from `Content-Length` alone, before the method or the id is
        // looked at — so it cannot become an id oracle: a WRONG id over the cap answers the
        // same 413 as the right one, and a `DELETE` does too.
        const ID: &str = "b7c1f0a94e2d8c3b5a6f7e8d9c0b1a2f3e4d5c6b7a8998776655443322110ff2";
        let bound = bound(&[ID]);
        let over = MAX_BODY + 1;
        for (what, request) in [
            (
                "the right id",
                format!("POST /hook/{ID} HTTP/1.1\r\nHost: x\r\nContent-Length: {over}\r\n\r\n"),
            ),
            (
                "a wrong id",
                format!("POST /hook/nope HTTP/1.1\r\nHost: x\r\nContent-Length: {over}\r\n\r\n"),
            ),
            (
                "a wrong method",
                format!("DELETE /hook/{ID} HTTP/1.1\r\nHost: x\r\nContent-Length: {over}\r\n\r\n"),
            ),
            (
                "a lowercase header name",
                format!("POST /hook/{ID} HTTP/1.1\r\nHost: x\r\ncontent-length: {over}\r\n\r\n"),
            ),
        ] {
            let status = raw_request(bound.addr, &request);
            assert!(
                status.contains("413"),
                "{what} over the cap → 413, got {status:?}"
            );
        }
        // Exactly at the cap is not over it, and a length nobody can parse is the uniform
        // 404 (a body that cannot be measured cannot be bounded).
        let at_the_cap = "日".repeat(MAX_BODY / 3) + &"x".repeat(MAX_BODY % 3);
        assert!(raw_request(
            bound.addr,
            &format!(
                "POST /hook/{ID} HTTP/1.1\r\nHost: x\r\nContent-Length: {MAX_BODY}\r\n\r\n{at_the_cap}"
            ),
        )
        .contains("200"));
        assert!(raw_request(
            bound.addr,
            &format!("POST /hook/{ID} HTTP/1.1\r\nHost: x\r\nContent-Length: banana\r\n\r\n"),
        )
        .contains("404"));
        bound.registry.shutdown();
    }

    /// A POST whose request line, headers and body are all the awkward kind: a query
    /// string, a repeated header, a header name in mixed case, an empty header, a value
    /// holding colons and wide text, a line that is no header at all (dropped), and a JSON
    /// body of CRLF and unicode lines sized exactly by its `Content-Length` in bytes.
    const RICH_BODY: &str =
        "{\"ref\": \"refs/heads/main\",\r\n \"msg\": \"fix ünï 日本 — it's \\\"done\\\"\"}\r\n";

    fn rich_post(target: &str) -> String {
        format!(
            "POST {target} HTTP/1.1\r\nHost: git.example\r\nX-Forge-Event: push\r\nAccept: text/plain\r\nX-Empty:\r\naccept:  application/json \r\nX-Title: ünï: 日本 — colon: inside\r\nnot a header\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{RICH_BODY}",
            RICH_BODY.len()
        )
    }

    #[test]
    fn a_post_arrives_as_its_request_with_the_id_redacted() {
        const ID: &str = "b7c1f0a94e2d8c3b5a6f7e8d9c0b1a2f3e4d5c6b7a8998776655443322110ff2";
        let mut bound = bound(&[ID]);
        let source = bound.source(0);
        let stop = StopToken::new();
        let ran = std::thread::spawn({
            let stop = stop.clone();
            move || delivered(source.as_ref(), &stop)
        });
        let status = raw_request(bound.addr, &rich_post(&format!("/hook/{ID}?source=forge")));
        assert!(status.contains("200"), "{status:?}");
        let request = ran.join().unwrap().expect("the request rang the doorbell");
        assert_eq!(
            request,
            WebhookRequest {
                method: "POST".into(),
                path: "/hook/***?source=forge".into(),
                body: RICH_BODY.into(),
                headers: BTreeMap::from([
                    ("accept".into(), "text/plain, application/json".into()),
                    ("content-length".into(), RICH_BODY.len().to_string()),
                    ("content-type".into(), "application/json".into()),
                    ("host".into(), "git.example".into()),
                    ("x-empty".into(), String::new()),
                    ("x-forge-event".into(), "push".into()),
                    ("x-title".into(), "ünï: 日本 — colon: inside".into()),
                ]),
            }
        );
        assert!(
            !format!("{request:?}").contains(ID),
            "the secret never leaves the adapter"
        );

        // A bare GET has no body and no query.
        let mut bound = bound;
        drop(bound.sources.drain(..));
        let source = bound.registry.register(ID);
        let ran = std::thread::spawn({
            let stop = stop.clone();
            move || delivered(source.as_ref(), &stop)
        });
        let get = format!("GET /hook/{ID} HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(raw_request(bound.addr, &get).contains("200"));
        let request = ran.join().unwrap().expect("a GET rings too");
        assert_eq!(
            (
                request.method.as_str(),
                request.path.as_str(),
                request.body.as_str()
            ),
            ("GET", "/hook/***", "")
        );
        stop.stop();
        bound.registry.shutdown();
    }

    #[test]
    fn a_body_sent_after_its_head_still_arrives() {
        // A forge that writes the head, then the body a moment later, inside the budget.
        const ID: &str = "split-long-secret";
        let mut bound = bound(&[ID]);
        let source = bound.source(0);
        let stop = StopToken::new();
        let ran = std::thread::spawn({
            let stop = stop.clone();
            move || delivered(source.as_ref(), &stop)
        });
        let raw = rich_post(&format!("/hook/{ID}"));
        let (head, body) = raw.split_at(raw.find("\r\n\r\n").unwrap() + 4);
        let mut peer = TcpStream::connect(bound.addr).unwrap();
        peer.write_all(head.as_bytes()).unwrap();
        peer.flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // Split mid-character too: the body is bytes until it is whole.
        let (first, rest) = body.as_bytes().split_at(body.find('日').unwrap() + 1);
        peer.write_all(first).unwrap();
        peer.flush().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        peer.write_all(rest).unwrap();
        let status = raw_on(&peer, "");
        assert!(status.contains("200"), "{status:?}");
        assert_eq!(ran.join().unwrap().map(|r| r.body), Some(RICH_BODY.into()));
        stop.stop();
        bound.registry.shutdown();
    }

    #[test]
    fn a_declared_body_never_sent_is_evicted_for_a_right_and_a_wrong_id_alike() {
        // The body is read before the id is matched, so a peer that declares a body and
        // sends none is evicted without an answer — whether or not its id is right. The
        // server's wait on a body is therefore no id oracle, and nothing is delivered.
        const ID: &str = "b7c1f0a94e2d8c3b5a6f7e8d9c0b1a2f3e4d5c6b7a8998776655443322110ff2";
        let mut bound = bound_under(&[ID], TEST_BUDGET);
        let source = Arc::new(bound.source(0));
        for id in [ID, "wrong-long-secret"] {
            let mut peer = TcpStream::connect(bound.addr).unwrap();
            peer.write_all(
                format!("POST /hook/{id} HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nab")
                    .as_bytes(),
            )
            .unwrap();
            peer.flush().unwrap();
            let waited = wait_for_close(&peer, TEST_BUDGET * 20);
            assert!(
                waited < TEST_BUDGET * 10,
                "{id}: evicted on the budget ({waited:?})"
            );
        }
        let stop = StopToken::new();
        let stopper = std::thread::spawn({
            let stop = stop.clone();
            move || {
                std::thread::sleep(STOP_POLL * 3);
                stop.stop();
            }
        });
        assert_eq!(
            next_delivery_within(&source, &stop, Duration::from_secs(5)),
            DeliveryOutcome::Interrupted,
            "a request whose body never came rang nothing"
        );
        stopper.join().unwrap();
        bound.registry.shutdown();
    }

    #[test]
    fn a_burst_while_nothing_consumes_retains_one_request() {
        // The bound on what an id holds while its run is in flight: fifty authenticated
        // requests, nobody reading. Each is accepted, the id holds the LAST one and a single
        // pending ring — the channel's whole capacity — and the next delivery is that last
        // request, with no stale backlog behind it.
        let registry = WebhookRegistry::new("127.0.0.1:1".parse().unwrap());
        let source = Arc::new(registry.register("burst-long-secret"));
        let request = |i: usize| WebhookRequest {
            method: "POST".into(),
            path: "/hook/***".into(),
            body: format!("req #{i} ✓"),
            headers: BTreeMap::new(),
        };
        for i in 1..=50 {
            assert!(
                dispatch(&registry.routes, "burst-long-secret", request(i)),
                "request {i} is accepted"
            );
        }
        {
            let routes = read_lock(&registry.routes);
            let route = &routes["burst-long-secret"];
            assert_eq!(*lock(&route.bell.latest), Some(request(50)));
            assert!(
                matches!(route.tx.try_send(()), Err(TrySendError::Full(()))),
                "one ring is pending, and it is the whole backlog"
            );
        }
        // Arm over an idle listener so `next_delivery` has a live endpoint to wait on.
        registry.arm_on(ScriptedListener::new(Vec::new()), TEST_BUDGET);
        let stop = StopToken::new();
        assert_eq!(
            next_delivery_within(&source, &stop, Duration::from_secs(5)),
            DeliveryOutcome::Delivered(request(50))
        );
        let stopper = std::thread::spawn({
            let stop = stop.clone();
            move || {
                std::thread::sleep(STOP_POLL * 3);
                stop.stop();
            }
        });
        assert_eq!(
            next_delivery_within(&source, &stop, Duration::from_secs(5)),
            DeliveryOutcome::Interrupted,
            "nothing stale is left behind the delivered request"
        );
        stopper.join().unwrap();
        registry.shutdown();
    }

    #[test]
    fn a_spurious_ring_delivers_nothing() {
        // A ring whose request already went out with an earlier wake (see `Doorbell`) finds
        // the slot empty, and waits again rather than delivering an empty request.
        let registry = WebhookRegistry::new("127.0.0.1:1".parse().unwrap());
        let source = Arc::new(registry.register("spurious-long-secret"));
        registry.arm_on(ScriptedListener::new(Vec::new()), TEST_BUDGET);
        read_lock(&registry.routes)["spurious-long-secret"]
            .tx
            .try_send(())
            .unwrap();
        let stop = StopToken::new();
        let stopper = std::thread::spawn({
            let stop = stop.clone();
            move || {
                std::thread::sleep(STOP_POLL * 3);
                stop.stop();
            }
        });
        assert_eq!(
            next_delivery_within(&source, &stop, Duration::from_secs(5)),
            DeliveryOutcome::Interrupted
        );
        stopper.join().unwrap();
        registry.shutdown();
    }
}
