//! The real [`WebhookSource`] adapter: a shared inbound HTTP server over the blocking
//! `tiny_http` crate (ADR-0055).
//!
//! This is the **only** place in the system that binds an inbound socket. The engine
//! defines the [`WebhookSource`] port and owns the fire policy (run once, coalesce a
//! burst — [`afkd_engine::webhook`]); this adapter is the **dumb source**: it binds one
//! port (`127.0.0.1:8787` by default, or whatever `listen` names — bound as-is),
//! authenticates each request against the registered ids, and rings the
//! doorbell of the matching id's channel. The request body is **ignored** (doorbell
//! only), so no untrusted external data reaches the engine.
//!
//! ## One shared server, many ids (the deviation from `watch`)
//!
//! Unlike the filesystem [`SystemFsWatch`](crate::fswatch::SystemFsWatch), where each
//! trigger owns an independent source, a webhook needs a **single** bound TCP port that
//! many triggers register their secret id against — a supervisor thread per trigger
//! cannot each bind the same port. So the [`WebhookRegistry`] owns the one socket and its
//! accept thread; each trigger gets a channel-backed [`WebhookRegistration`] handle keyed
//! by its id. New ids can register at any time (cold reload adds them to the shared
//! routing table the running accept thread reads).
//!
//! ## Authentication = capability URL, the id IS the secret
//!
//! A request to `/hook/<id>` is authenticated iff `<id>` **constant-time** matches a
//! registered id ([`ct_eq`]). afkd generates no id and stores no separate token — the
//! unguessable path *is* the authorization. A non-match is a uniform `404` (so the
//! endpoint is not an id-existence oracle) and never reaches the engine.
//!
//! ## Lazy bind + stop at the source (ADR-0016 §6/§9 parity with `watch`)
//!
//! The socket is bound on the **first** [`WebhookSource::next_delivery`] — the arm point,
//! reached only under the supervisor's drive loop, never by hermetic `validate`. A bind
//! failure (port in use) is reported once through the [`LogSink`] (ADR-0027, exactly like
//! [`LazyFsWatch`](crate::fswatch::LazyFsWatch)'s "cannot arm") and every call then drains,
//! so those services never fire but the supervisor is not crashed. Each `next_delivery`
//! blocks on its channel in short polls so a flipped [`StopToken`] drains promptly.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use tiny_http::{Method, Request, Response, Server};

use crate::sync::lock;
use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::sync::StopToken;
use afkd_engine::webhooksource::{DeliveryOutcome, WebhookSource};

/// How long a blocked [`WebhookRegistration::next_delivery`] — and the accept loop —
/// parks between stop checks, so a flipped [`StopToken`]/shutdown flag is honoured
/// promptly without busy-spinning. Mirrors `fswatch::STOP_POLL`.
const STOP_POLL: Duration = Duration::from_millis(50);

/// The largest request body the server will accept before dispatching (64 KiB). The
/// body is **ignored** (doorbell), but a client must not tie up the single accept thread
/// with an unbounded upload — an over-cap `Content-Length` is rejected `413` before the
/// id is even matched.
const MAX_BODY: usize = 64 * 1024;

/// The shared id → doorbell-channel routing table, shared between the [`WebhookRegistry`]
/// (which inserts/removes ids) and the accept thread (which reads it to dispatch).
type Routes = Arc<RwLock<HashMap<String, Sender<()>>>>;

/// The process-shared webhook doorbell registry: an id→channel routing table plus the
/// lazily-bound accept loop. Binds **one** server on first arm (ADR-0055).
///
/// Held behind an `Arc` so each [`WebhookRegistration`] can retain it (to RAII-unregister
/// its id on drop) and the app layer can retain it (to [`shutdown`](Self::shutdown) the
/// accept thread after the supervisor joins).
pub struct WebhookRegistry {
    /// The single address the shared server binds — the default `127.0.0.1:8787` is
    /// resolved by the app layer, but a `listen` may name any `host:port`; this is the
    /// parsed result, bound as-is.
    addr: SocketAddr,
    /// The id → doorbell-channel map, matched constant-time by the accept thread.
    routes: Routes,
    /// The bound server, built on first `arm`. `None` = not yet armed; `Some(Some)` =
    /// bound; `Some(None)` = the bind failed (every `next_delivery` then drains). Mirrors
    /// [`LazyFsWatch`](crate::fswatch::LazyFsWatch)'s tri-state.
    server: Mutex<Option<Option<Arc<WebhookServer>>>>,
    /// Where the arm-time "cannot bind" diagnostic goes (ADR-0027) — routed off the
    /// interactive alternate screen into the service scrollback, or to the console under
    /// the default sink, exactly like the file watcher's arm failure.
    sink: Arc<dyn LogSink>,
}

impl WebhookRegistry {
    /// A registry that will bind `addr` on first arm, routing its arm-time diagnostic
    /// through `sink`. The socket is **not** bound now (so hermetic `validate` stays
    /// socket-free); it is built on the first [`WebhookSource::next_delivery`].
    pub fn new(addr: SocketAddr, sink: Arc<dyn LogSink>) -> Arc<Self> {
        Arc::new(Self {
            addr,
            routes: Arc::new(RwLock::new(HashMap::new())),
            server: Mutex::new(None),
            sink,
        })
    }

    /// The address this registry binds — used by the app layer to detect a `listen`
    /// change across a reload (which needs a restart, since a live socket cannot rebind).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Register `id` and return the [`WebhookSource`] a webhook trigger blocks on. Mints a
    /// doorbell channel, inserts its sender under `id` in the shared routing table (so the
    /// accept thread — whether already running or bound later — can reach it), and hands
    /// back a channel-backed handle that RAII-unregisters `id` on drop.
    pub fn register(self: &Arc<Self>, id: &str) -> Box<dyn WebhookSource + Send + Sync> {
        let (tx, rx) = std::sync::mpsc::channel();
        write_lock(&self.routes).insert(id.to_string(), tx);
        Box::new(WebhookRegistration {
            id: id.to_string(),
            rx: Mutex::new(rx),
            registry: Arc::clone(self),
        })
    }

    /// Remove `id` from the routing table (a request for it then 404s). Called from
    /// [`WebhookRegistration::drop`] so a reloaded-away trigger stops matching.
    fn unregister(&self, id: &str) {
        write_lock(&self.routes).remove(id);
    }

    /// Build (once) and return the shared server, or `None` if the bind failed (reported
    /// once through the sink). Takes the build lock only for the build/clone — the bound
    /// server's accept loop runs on its own thread, never under this lock.
    fn arm(&self) -> Option<Arc<WebhookServer>> {
        let mut held = lock(&self.server);
        if held.is_none() {
            *held = Some(
                match WebhookServer::bind(self.addr, Arc::clone(&self.routes)) {
                    Ok(server) => Some(Arc::new(server)),
                    Err(e) => {
                        // Routed through the sink (ADR-0027), byte-for-byte the file
                        // watcher's arm-failure line — NEVER a raw terminal write.
                        self.sink.write_line(
                            LogStream::Stderr,
                            format!(
                                "webhook: cannot bind {}, these services will not fire: {e}\n",
                                self.addr
                            )
                            .as_bytes(),
                        );
                        None
                    }
                },
            );
        }
        held.as_ref().and_then(|o| o.clone())
    }

    /// Install a server built over a listener the test holds live, filling the same
    /// `server` slot [`arm`](Self::arm) fills — so a later `next_delivery → arm` sees it
    /// present and reuses it (no rebind). Lets a test arm *synchronously* from a socket it
    /// never dropped, closing the bind-and-drop and sleep-and-hope windows at once.
    #[cfg(test)]
    fn arm_on(&self, listener: std::net::TcpListener) {
        let server = WebhookServer::from_listener(listener, Arc::clone(&self.routes));
        *lock(&self.server) = Some(Some(Arc::new(server)));
    }

    /// Stop the shared accept thread (flip its flag and join it). Idempotent — a registry
    /// that never armed has no server to stop. Called by the app layer **after** the
    /// supervisor thread joins, mirroring the child-process-group teardown.
    pub fn shutdown(&self) {
        if let Some(Some(server)) = lock(&self.server).as_ref() {
            server.shutdown();
        }
    }
}

/// A registration handle bound to one id on the shared server — the [`WebhookSource`] a
/// webhook trigger blocks on. Holds the receiving end of its id's doorbell channel and a
/// clone of the shared registry (to lazily arm the server and to RAII-unregister on drop).
pub(crate) struct WebhookRegistration {
    id: String,
    /// The receiving end of this id's doorbell channel, behind a `Mutex` so the handle is
    /// `Sync` (the supervisor holds the trigger across a scoped thread).
    rx: Mutex<Receiver<()>>,
    registry: Arc<WebhookRegistry>,
}

impl WebhookSource for WebhookRegistration {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        // Bind the shared server on the first call — the arm point, reached only by `run`
        // (never by hermetic `validate`). A failed bind drains every call with no fire.
        if self.registry.arm().is_none() {
            return DeliveryOutcome::Interrupted;
        }
        let rx = lock(&self.rx);
        loop {
            if stop.is_stopped() {
                return DeliveryOutcome::Interrupted;
            }
            // Block until the next authenticated request rings this id's doorbell, waking
            // every STOP_POLL to re-check stop.
            match rx.recv_timeout(STOP_POLL) {
                Ok(()) => {
                    // Drain whatever else buffered so a burst during an in-flight run
                    // coalesces to one `Fired` (the single-slot rule, ADR-0016 §4).
                    while rx.try_recv().is_ok() {}
                    return DeliveryOutcome::Fired;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                // The server dropped its sender (shutdown): drain like a stop.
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

/// The bound `tiny_http` server + its accept thread. Owned by the [`WebhookRegistry`];
/// dropping it stops the accept loop and joins the thread.
struct WebhookServer {
    /// Flipped to stop the accept loop; the loop polls it every `recv_timeout`.
    stop: Arc<AtomicBool>,
    /// The accept thread handle, joined on [`Self::shutdown`]/drop.
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WebhookServer {
    /// Bind `addr` and spawn the accept thread routing authenticated requests into
    /// `routes`. A bind failure (port in use, permission) is returned as a string so the
    /// registry can report it through the sink and drain (never crash the supervisor).
    fn bind(addr: SocketAddr, routes: Routes) -> Result<Self, String> {
        let server = Server::http(addr).map_err(|e| e.to_string())?;
        Ok(Self::serve(server, routes))
    }

    /// Spawn the accept thread over an already-bound `server`, routing authenticated
    /// requests into `routes`. Split out of [`bind`](Self::bind) so a test can hand the
    /// *same* accept path a listener it already holds open (avoiding the bind-and-drop
    /// port race), with no change to the production bind.
    fn serve(server: Server, routes: Routes) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("afkd-webhook".into())
            .spawn(move || accept_loop(server, &routes, &thread_stop))
            .ok();
        Self {
            stop,
            handle: Mutex::new(handle),
        }
    }

    /// Build a server over a listener the test already bound and holds live, so the
    /// accept path takes over a socket that is never dropped between probe and arm.
    #[cfg(test)]
    fn from_listener(listener: std::net::TcpListener, routes: Routes) -> Self {
        Self::serve(
            Server::from_listener(listener, None).expect("from_listener on a bound socket"),
            routes,
        )
    }

    /// Stop the accept loop (flip the flag, then join the thread). Idempotent.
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

/// The accept loop: receive each request (waking every `STOP_POLL` to honour the stop
/// flag), authenticate it, and ring the matching id's doorbell. Runs on its own thread.
fn accept_loop(server: Server, routes: &Routes, stop: &AtomicBool) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match server.recv_timeout(STOP_POLL) {
            Ok(Some(request)) => handle_request(request, routes),
            // No request this window: loop and re-check the stop flag.
            Ok(None) => continue,
            // A fatal accept error ends the loop (the socket is gone).
            Err(_) => return,
        }
    }
}

/// Authenticate one request and respond. A `POST`/`GET` to `/hook/<id>` whose `<id>`
/// constant-time matches a registered id rings that doorbell and answers `200`; every
/// other request — wrong method, malformed path, or an unknown id — gets a uniform `404`
/// (so the endpoint is not an id-existence oracle); an oversize body is rejected `413`
/// before dispatch (see [`MAX_BODY`]). The body is never read.
fn handle_request(request: Request, routes: &Routes) {
    // Reject an oversize body before dispatch so a large/slow upload cannot tie up the
    // single accept thread. The body itself is ignored (doorbell only).
    if request.body_length().is_some_and(|len| len > MAX_BODY) {
        let _ = request.respond(Response::empty(413));
        return;
    }
    let method_ok = matches!(request.method(), Method::Post | Method::Get);
    // Strip any query string, then take the id after the `/hook/` prefix.
    let path = request.url().split('?').next().unwrap_or("");
    let id = path.strip_prefix("/hook/").filter(|id| !id.is_empty());
    let fired = match (method_ok, id) {
        (true, Some(candidate)) => dispatch(routes, candidate),
        _ => false,
    };
    let status = if fired { 200 } else { 404 };
    let _ = request.respond(Response::empty(status));
}

/// Ring the doorbell of the registered id that constant-time matches `candidate`,
/// returning whether one did. The match is [`ct_eq`], not a `HashMap` lookup, so a
/// near-miss cannot be recovered byte-by-byte through a timing oracle.
fn dispatch(routes: &Routes, candidate: &str) -> bool {
    let map = read_lock(routes);
    for (id, sender) in map.iter() {
        if ct_eq(id.as_bytes(), candidate.as_bytes()) {
            // A receiver gone (the trigger dropped) is harmless — the id would have been
            // unregistered; treat a send failure as "not delivered".
            return sender.send(()).is_ok();
        }
    }
    false
}

/// Constant-time byte-slice equality. Returns `false` immediately on a length mismatch
/// (the id length is not secret — ids are fixed-ish random), then XORs every byte and
/// tests the accumulator **once**, so the comparison time does not depend on *where* two
/// equal-length inputs first differ. Never short-circuits on a differing byte.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Read-lock the routes table, recovering a poisoned lock.
fn read_lock(
    m: &RwLock<HashMap<String, Sender<()>>>,
) -> std::sync::RwLockReadGuard<'_, HashMap<String, Sender<()>>> {
    m.read().unwrap_or_else(|p| p.into_inner())
}

/// Write-lock the routes table, recovering a poisoned lock.
fn write_lock(
    m: &RwLock<HashMap<String, Sender<()>>>,
) -> std::sync::RwLockWriteGuard<'_, HashMap<String, Sender<()>>> {
    m.write().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::log::stdio_sink;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    /// A bound registry on an ephemeral loopback port, **already armed** over the very
    /// listener that grabbed the port, with `ids` registered. Returns the registry, the
    /// bound address, and the per-id sources.
    ///
    /// The listener is bound once and moved *live* into the accept path (`arm_on`) — it is
    /// never dropped and re-bound. That closes two races the old probe-and-drop shape had:
    /// a sibling test could not steal the freed port before the registry re-bound it
    /// (bind-and-drop), and a POST can no longer race an unbound socket, since the socket
    /// is listening the moment `bound` returns (no `sleep`-and-hope for a background arm).
    fn bound(
        ids: &[&str],
    ) -> (
        Arc<WebhookRegistry>,
        SocketAddr,
        Vec<Box<dyn WebhookSource + Send + Sync>>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let registry = WebhookRegistry::new(addr, stdio_sink());
        let sources: Vec<_> = ids.iter().map(|id| registry.register(id)).collect();
        // Arm synchronously over the held listener: the port is bound throughout, so a
        // later `next_delivery → arm` reuses this server and never rebinds.
        registry.arm_on(listener);
        (registry, addr, sources)
    }

    /// Send a raw `POST /hook/<id>` over a fresh TCP connection and return the response
    /// status line (dependency-free, like a minimal test stub).
    fn post(addr: SocketAddr, path: &str) -> String {
        raw_request(
            addr,
            &format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"),
        )
    }

    /// Send `raw` bytes and return the first line of the response.
    fn raw_request(addr: SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        text.lines().next().unwrap_or("").to_string()
    }

    /// Wait for the next delivery, returning whether it fired. `next_delivery` blocks
    /// (internally polling `stop` every `STOP_POLL`) until a terminal outcome — a `Fired`
    /// (the awaited request) or an `Interrupted` (stop/disconnect) — so one call suffices.
    fn drain_for_fire(source: &dyn WebhookSource, stop: &StopToken) -> bool {
        matches!(source.next_delivery(stop), DeliveryOutcome::Fired)
    }

    #[test]
    fn ct_eq_matches_only_equal_slices() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secre")); // length mismatch
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn a_matching_post_fires_the_registered_id() {
        let (registry, addr, mut sources) = bound(&["alpha-long-secret", "beta-long-secret"]);
        let alpha = sources.remove(0);
        let stop = StopToken::new();

        // The registry is already armed over its held listener, so block on alpha's
        // source on a background thread and POST its id — no wait for a background bind.
        let a = std::thread::spawn({
            let stop = stop.clone();
            move || drain_for_fire(alpha.as_ref(), &stop)
        });
        let status = post(addr, "/hook/alpha-long-secret");
        assert!(status.contains("200"), "matching id → 200, got {status:?}");
        assert!(a.join().unwrap(), "the matching id's source fired");

        stop.stop();
        registry.shutdown();
    }

    #[test]
    fn an_unknown_id_is_404_and_does_not_fire() {
        let (registry, addr, mut sources) = bound(&["known-long-secret"]);
        let known = sources.remove(0);
        let stop = StopToken::new();

        // The registry is armed over its held listener; keep a source blocked (it will
        // not fire on a wrong id) while we probe, then drain it on stop.
        let armer = std::thread::spawn({
            let stop = stop.clone();
            let known = known;
            move || {
                let _ = known.next_delivery(&stop);
            }
        });
        let status = post(addr, "/hook/wrong-secret");
        assert!(status.contains("404"), "unknown id → 404, got {status:?}");
        // Also a wrong method / malformed path is 404.
        assert!(raw_request(addr, "GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").contains("404"));

        stop.stop();
        armer.join().unwrap();
        registry.shutdown();
    }

    #[test]
    fn an_oversize_body_is_rejected_413() {
        let (registry, addr, _sources) = bound(&["some-long-secret"]);
        let stop = StopToken::new();
        // The registry is armed over its held listener; keep a source blocked while we
        // probe the oversize-body path.
        let armer = {
            let s = registry.register("armer-id-long-secret");
            let stop = stop.clone();
            std::thread::spawn(move || {
                let _ = s.next_delivery(&stop);
            })
        };
        // A Content-Length beyond the cap is rejected before the id is matched.
        let status = raw_request(
            addr,
            "POST /hook/some-long-secret HTTP/1.1\r\nHost: x\r\nContent-Length: 999999\r\n\r\n",
        );
        assert!(
            status.contains("413"),
            "oversize body → 413, got {status:?}"
        );
        stop.stop();
        armer.join().unwrap();
        registry.shutdown();
    }

    #[test]
    fn bind_failure_routes_through_the_sink_and_drains() {
        // Capture the arm-time "cannot bind" line (ADR-0027 parity with the file watcher).
        #[derive(Default)]
        struct Capture {
            lines: Mutex<Vec<String>>,
        }
        impl LogSink for Capture {
            fn write_line(&self, _stream: LogStream, line: &[u8]) {
                self.lines
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(String::from_utf8_lossy(line).into_owned());
            }
        }
        // Occupy a port and *hold it open*, then point a registry at the same address so
        // its real `arm` bind fails — this deliberately keeps the listener live (no
        // bind-and-drop race: the failure is the point).
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        let capture = Arc::new(Capture::default());
        let registry = WebhookRegistry::new(addr, Arc::clone(&capture) as Arc<dyn LogSink>);
        let source = registry.register("id-long-secret");
        let stop = StopToken::new();
        // The first next_delivery tries to bind, fails, and drains.
        assert_eq!(
            source.next_delivery(&stop),
            DeliveryOutcome::Interrupted,
            "a failed bind drains"
        );
        let lines = capture.lines.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(lines.len(), 1, "exactly one diagnostic");
        assert!(lines[0].contains("cannot bind"), "{:?}", lines[0]);
        assert!(lines[0].ends_with('\n'), "{:?}", lines[0]);
        drop(lines);
        // A second call does not re-emit (the failed bind is cached).
        assert_eq!(source.next_delivery(&stop), DeliveryOutcome::Interrupted);
        assert_eq!(
            capture
                .lines
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len(),
            1
        );
        drop(occupied);
    }

    #[test]
    fn shutdown_joins_cleanly_without_arming() {
        // A registry that never armed has no accept thread — shutdown is a no-op. The
        // probe is dropped only to mint a plausible address; nobody ever binds it, so
        // there is no bind-and-drop race to lose.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let registry = WebhookRegistry::new(addr, stdio_sink());
        registry.shutdown(); // must not panic or hang
    }
}
