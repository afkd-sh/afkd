//! The real [`WebhookSource`] adapter: a shared inbound HTTP doorbell over a hand-rolled
//! blocking accept loop (ADR-0055, amended 2026-09-08 and 2026-09-30).
//!
//! This is the **only** place in the system that binds an inbound socket. The engine
//! defines the [`WebhookSource`] port and owns the run policy (run once per delivery —
//! [`afkd_engine::webhook`]); this adapter is the **dumb source**: it binds one
//! port (`127.0.0.1:8787` by default, or whatever `listen` names — bound as-is),
//! authenticates each request against the registered ids, and rings the
//! doorbell of the matching id with the request that rang it: its method, its path with
//! the id redacted, its headers, and a body of at most [`MAX_BODY`] bytes, which a v2
//! `on_run(run, request)` is passed (lang-v2 §13.6).
//!
//! ## One request per id, however many arrive (the latest wins)
//!
//! A run can take hours, and an id may be rung any number of times meanwhile — a busy
//! repo, a forge's retry storm, a leaked secret. So what an id retains is bounded **at
//! dispatch**, not where it is consumed: its [`Doorbell`] holds one latest request, which
//! each authenticated request overwrites, and a one-deep ring. A burst therefore costs one
//! request (≤ [`MAX_BODY`] of body plus a head of ≤ [`MAX_HEAD`]) and runs once, with the
//! last request of the burst.
//!
//! ## One shared server, many ids (the deviation from `watch`)
//!
//! Unlike the filesystem [`SystemFsWatch`](crate::fswatch::SystemFsWatch), where each
//! trigger owns an independent source, a webhook needs a **single** bound TCP port that
//! many triggers register their secret id against — a supervisor thread per trigger
//! cannot each bind the same port. So the [`WebhookRegistry`] owns the one socket and its
//! accept thread; each trigger gets a channel-backed [`WebhookRegistration`] handle keyed
//! by its id. New ids can register at any time (cold reload adds them to the shared
//! routing table the running accept thread reads), and an id already registered is
//! **joined, not replaced**: a reload rebuilds every trigger before it decides which
//! builds to keep, so one id is briefly held twice (see [`Route`]).
//!
//! ## Authentication = capability URL, the id IS the secret
//!
//! A request to `/hook/<id>` is authenticated iff `<id>` **constant-time** matches a
//! registered id ([`ct_eq`]). afkd generates no id and stores no separate token — the
//! unguessable path *is* the authorization. A non-match is a uniform `404` (so the
//! endpoint is not an id-existence oracle) and never reaches the engine. The body is read
//! **before** the id is matched, for a right and a wrong id alike, so how long the server
//! waits on a body says nothing about the id either; and the id never leaves this module
//! — the path the engine sees reads `/hook/***`.
//!
//! ## Why the loop is hand-rolled, and what it bounds
//!
//! The endpoint used to run on `tiny_http`, which exposed no per-connection read timeout
//! and cloned each accepted socket through an `unwrap` — so at the process fd ceiling it
//! **panicked its own accept thread** and the doorbell went permanently deaf while the
//! services it fed still read `armed`. This loop is the control plane's shape instead
//! ([`crate::webhook`] ↔ `afkd_app::host`), and it bounds all three:
//!
//! - **A half-sent request is evicted.** Every connection is served under one
//!   [`REQUEST_READ_TIMEOUT`] budget for its *whole* life, re-armed with the remaining
//!   time before each read — so a peer dribbling one byte at a time is evicted at the
//!   deadline, not at the deadline times the byte count.
//! - **An accept error is classified, not fatal.** Only a listener that is gone ends the
//!   loop ([`accept_is_fatal`]); `EMFILE` at the fd ceiling backs off one `STOP_POLL` and
//!   keeps accepting, so the endpoint answers again the moment the pressure passes.
//! - **A death is visible.** The loop records why it stopped, and
//!   [`WebhookServer::death`] also reports a loop thread that vanished without a word (a
//!   panic) — so the liveness signal does not depend on a clean exit.
//!
//! ## Lazy bind + fault park (ADR-0016 §6/§9 parity with `watch`)
//!
//! The socket is bound on the **first** [`WebhookSource::next_delivery`] — the arm point,
//! reached only under the supervisor's drive loop, never by hermetic `validate`. A bind
//! failure, and a live endpoint that later dies, both end the delivery with
//! [`DeliveryOutcome::Failed`], which the engine's `WebhookTrigger` turns into a
//! `DriveOutcome::Faulted`: the supervisor parks those services `Crashed` with the reason
//! and a restart retries, exactly as [`LazyFsWatch`](crate::fswatch::LazyFsWatch)'s arm
//! failure does. A doorbell nobody can ring never reads as `armed`.
//!
//! Each `next_delivery` blocks on its channel in short polls so a flipped [`StopToken`]
//! drains promptly; the same poll is what notices a dead endpoint.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nix::libc;

use afkd_engine::secret::ct_eq;
use afkd_engine::sync::{lock, read_lock, write_lock, StopToken, STOP_POLL};
use afkd_engine::webhooksource::{DeliveryOutcome, WebhookRequest, WebhookSource};

/// The largest request body the server will accept (64 KiB). The body is read into the
/// delivery, bounded by this cap, and never into a decision: a client must not tie up a
/// handler or the daemon's memory with an unbounded upload — an over-cap `Content-Length`
/// is rejected `413` before the id is even matched, so the cap is not an id oracle either.
const MAX_BODY: usize = 64 * 1024;

/// The largest request head (request line + headers) the server will read (16 KiB).
/// A head over the cap earns the same uniform `404` as a wrong id — an oversized id must
/// not be distinguishable from a merely wrong one — rather than a silent close.
const MAX_HEAD: usize = 16 * 1024;

/// How long one connection has, in total, to deliver a complete request head and its
/// declared body. This is a
/// **whole-connection deadline**, not a per-read timeout: the socket's read timeout is
/// re-armed with the *remaining* budget before every read, so a peer dribbling a byte at
/// a time is evicted at the deadline rather than living forever behind a timeout that
/// keeps being reset. Mirrors the control plane's `HANDSHAKE_READ_TIMEOUT` — a real
/// client's request head is sub-millisecond on loopback and well under a second over any
/// live link, so 2s is generous for a forge and prompt for a slowloris.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// One id's route: its [`Doorbell`] — the channel the accept thread rings and the latest
/// request it carries — plus how many live [`WebhookRegistration`]s hold the id.
///
/// The refcount exists because a cold reload rebuilds **every** service's trigger before it
/// decides which of those builds to keep, so the same id is legitimately held twice for the
/// length of a reload: once by the running instance and once by a fresh build that is about
/// to be dropped (an unchanged service) or staged (a changed one). Keying the table on a
/// single sender made that second `register` evict the first: the running trigger's
/// receiver disconnected (it drained and stopped) and the throwaway build's `drop` then took
/// the id out of the table altogether, so every request 404'd until the daemon restarted.
/// The entry is therefore created once per id and removed only when the last holder drops,
/// and the doorbell is **shared** rather than re-minted: whichever registration is armed
/// consumes it, and a delivery is never routed into a channel nobody reads.
struct Route {
    /// Rings [`Doorbell::rx`]: a one-deep channel, so a ring already pending is the whole
    /// backlog.
    tx: SyncSender<()>,
    /// Shared with every live registration of this id, so a reload's throwaway build
    /// cannot orphan the doorbell the running trigger is blocked on.
    bell: Arc<Doorbell>,
    holders: usize,
}

/// What one id retains between its requests and the run they start: the latest request,
/// and the receiving end of its one-deep ring.
///
/// [`dispatch`] **overwrites** `latest` and then rings; a ring that finds the channel full
/// is already pending, so it is dropped — the pending ring will deliver this request. The
/// consumer takes `latest` only **after** it received a ring. So a ring never outruns its
/// request (the request is written first), and a request is never stranded: either its
/// ring is still pending, or a later wake already took it. A wake that finds `latest`
/// empty is spurious — its request went out with the wake before — and waits again.
struct Doorbell {
    /// The request of the latest authenticated delivery not yet taken.
    latest: Mutex<Option<WebhookRequest>>,
    /// The ring, behind a `Mutex` so the handle is `Sync` (the supervisor holds the trigger
    /// across a scoped thread).
    rx: Mutex<Receiver<()>>,
}

/// The shared id → doorbell routing table, shared between the [`WebhookRegistry`]
/// (which inserts/removes ids) and the accept thread (which reads it to dispatch).
type Routes = Arc<RwLock<HashMap<String, Route>>>;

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
    /// The bound server, built on first `arm` and rebuilt if the endpoint dies, so an
    /// operator restart brings the doorbell back. `None` = not yet armed, or the last
    /// arm failed: a failed bind is deliberately **not** cached, mirroring
    /// [`LazyFsWatch`](crate::fswatch::LazyFsWatch) — the failure faults the service, and
    /// the restart that follows must get a fresh attempt rather than a stale verdict.
    server: Mutex<Option<Arc<WebhookServer>>>,
}

impl WebhookRegistry {
    /// A registry that will bind `addr` on first arm. The socket is **not** bound now (so
    /// hermetic `validate` stays socket-free); it is built on the first
    /// [`WebhookSource::next_delivery`].
    pub fn new(addr: SocketAddr) -> Arc<Self> {
        Arc::new(Self {
            addr,
            routes: Arc::new(RwLock::new(HashMap::new())),
            server: Mutex::new(None),
        })
    }

    /// The address this registry binds — used by the app layer to detect a `listen`
    /// change across a reload (which needs a restart, since a live socket cannot rebind).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Register `id` and return the [`WebhookSource`] a webhook trigger blocks on. Mints
    /// `id`'s [`Route`] and its [`Doorbell`] on the first registration (so the accept thread, whether
    /// already running or bound later, can reach it) or joins the existing one, and hands
    /// back a handle that releases its hold on `id` on drop.
    ///
    /// Registering an id that is **already** registered joins its doorbell instead of
    /// replacing it: a reload holds the same id twice (see [`Route`]), and evicting the live
    /// sender there disconnected the running trigger.
    pub fn register(self: &Arc<Self>, id: &str) -> Box<dyn WebhookSource + Send + Sync> {
        let bell = {
            let mut routes = write_lock(&self.routes);
            let route = routes.entry(id.to_string()).or_insert_with(|| {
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
            id: id.to_string(),
            bell,
            registry: Arc::clone(self),
        })
    }

    /// Release one hold on `id`, removing it from the routing table (a request for it then
    /// 404s) only when the **last** holder drops. Called from
    /// [`WebhookRegistration::drop`] so a reloaded-away trigger stops matching while a
    /// reload's throwaway rebuild of a still-running one does not.
    fn unregister(&self, id: &str) {
        let mut routes = write_lock(&self.routes);
        if let Some(route) = routes.get_mut(id) {
            route.holders = route.holders.saturating_sub(1);
            if route.holders == 0 {
                routes.remove(id);
            }
        }
    }

    /// Build (once) and return the shared server, or the reason it cannot be built. A
    /// held server that reports [`WebhookServer::death`] is discarded and rebound — the
    /// accept loop drops its listener **before** it records the death, so a rebind can
    /// never race a listening fd that is still open. Takes the build lock only for the
    /// build/clone: the accept loop runs on its own thread, never under this lock.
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

    /// Stop the shared accept thread (flip its flag and join it). Idempotent — a registry
    /// that never armed has no server to stop. Called by the app layer **after** the
    /// supervisor thread joins, mirroring the child-process-group teardown.
    pub fn shutdown(&self) {
        if let Some(server) = lock(&self.server).as_ref() {
            server.shutdown();
        }
    }
}

/// A registration handle bound to one id on the shared server — the [`WebhookSource`] a
/// webhook trigger blocks on. Holds its id's [`Doorbell`] and a clone of the shared
/// registry (to lazily arm the server and to RAII-unregister on drop).
pub(crate) struct WebhookRegistration {
    id: String,
    /// This id's doorbell, `Arc`-shared with any sibling registration of the same id (see
    /// [`Route`]).
    bell: Arc<Doorbell>,
    registry: Arc<WebhookRegistry>,
}

/// The shared doorbell ring, unless a sibling registration of the same id currently
/// holds it. Poison-tolerant like [`lock`], but never *blocks*: a blocking wait here would
/// park past the [`StopToken`] the caller polls.
fn try_hold(rx: &Mutex<Receiver<()>>) -> Option<MutexGuard<'_, Receiver<()>>> {
    match rx.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl WebhookRegistration {
    /// The `Failed` outcome for an endpoint that has gone, as one standalone operator
    /// sentence — it reaches the service sink and the `crashed` alarm verbatim.
    fn lost(&self, cause: &str) -> DeliveryOutcome {
        DeliveryOutcome::Failed(format!(
            "webhook: the endpoint on {} stopped: {cause}",
            self.registry.addr
        ))
    }
}

impl WebhookSource for WebhookRegistration {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        // Bind the shared server on the first call — the arm point, reached only by `run`
        // (never by hermetic `validate`). A bind that fails faults this service instead of
        // draining it: a door that never opened must not leave the service reading `armed`.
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
            // Contended only when two *armed* triggers share one id (a config that declares
            // the same id twice): a reload's second holder never reads. Back off rather than
            // block, so stop stays responsive either way.
            let Some(rx) = try_hold(&self.bell.rx) else {
                if let Some(cause) = server.death() {
                    return self.lost(&cause);
                }
                stop.wait_timeout(STOP_POLL);
                continue;
            };
            // Block until the next authenticated request rings this id's doorbell, waking
            // every STOP_POLL to re-check stop and the endpoint's liveness.
            match rx.recv_timeout(STOP_POLL) {
                // A burst during an in-flight run left one ring and its last request, so
                // it is one `Delivered` (the single-slot rule, ADR-0016 §4). An empty slot
                // is a spurious ring (see [`Doorbell`]): wait for the next.
                Ok(()) => match lock(&self.bell.latest).take() {
                    Some(request) => return DeliveryOutcome::Delivered(request),
                    None => continue,
                },
                // The doorbell is quiet: only now ask whether it still exists, so a
                // delivery that landed just before the endpoint died is still delivered.
                Err(RecvTimeoutError::Timeout) => match server.death() {
                    Some(cause) => return self.lost(&cause),
                    None => continue,
                },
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

/// A listener the [`accept_loop`] can accept a connection from — the seam that lets a test
/// drive the loop over an exact sequence of accept errors with no real fd pressure, the
/// same shape the control plane's `AcceptStream` draws.
trait AcceptConn {
    /// Accept one connection, or the accept error.
    fn accept_conn(&self) -> io::Result<TcpStream>;
}

/// The production listener. It must already be **non-blocking** ([`WebhookServer::bind`]
/// sets it): the loop's stop flag is polled between accepts, so a blocking `accept` would
/// park the thread past a shutdown.
impl AcceptConn for TcpListener {
    fn accept_conn(&self) -> io::Result<TcpStream> {
        self.accept().map(|(stream, _)| stream)
    }
}

/// Whether an `accept` error ends the loop. Fatal is the closed set — the listener is
/// gone, or was never one; everything else is a stumble the loop must survive, because a
/// silent, permanent loss of the doorbell is worse than a 50ms retry cadence.
/// `ENOBUFS` shares `ErrorKind::Uncategorized` with the fatal `EBADF`/`ENOTSOCK`/`EFAULT`,
/// so `kind()` cannot tell a stumble from a dead listener — which is why this reads the errno.
///
/// Deliberately a twin of the control plane's `afkd_app::host::accept_is_fatal` rather
/// than a shared helper: `afkd-app` depends on `afkd-system`, so the dependency cannot run
/// the other way, and hoisting it down here would refactor the control plane's own loop.
/// The two errno sets are asserted separately, in each crate's tests.
fn accept_is_fatal(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP | libc::EFAULT)
    )
}

/// The bound listener + its accept thread. Owned by the [`WebhookRegistry`]; dropping it
/// stops the accept loop and joins the thread.
struct WebhookServer {
    /// Flipped to stop the accept loop; the loop polls it every `STOP_POLL`.
    stop: Arc<AtomicBool>,
    /// Why the accept loop stopped, written by the loop itself just before it exits (and
    /// after it has dropped the listener). Empty while it is serving.
    death: Arc<Mutex<Option<String>>>,
    /// How many connection handlers are live — incremented on the accept thread the moment
    /// a connection exists, decremented only once its socket has been dropped, so it is a
    /// true thread *and* fd gauge. Only the eviction tests read it back; production hands
    /// the loop its own clone and never asks.
    #[cfg(test)]
    live: Arc<AtomicUsize>,
    /// The accept thread handle, joined on [`Self::shutdown`]/drop.
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WebhookServer {
    /// Bind `addr` and spawn the accept thread routing authenticated requests into
    /// `routes`. A bind failure (port in use, permission) — or a thread the OS refuses to
    /// spawn — is returned as a string so the registry can fault the services that depend
    /// on it (never crash the supervisor).
    fn bind(addr: SocketAddr, routes: Routes) -> Result<Self, String> {
        let listener = TcpListener::bind(addr).map_err(|e| e.to_string())?;
        // Non-blocking, so the loop's stop flag is honoured between accepts.
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Self::from_listener(listener, routes, REQUEST_READ_TIMEOUT)
    }

    /// Spawn the accept thread over an already-bound listener, routing authenticated
    /// requests into `routes` and serving each connection under a `budget`. Split out of
    /// [`bind`](Self::bind) so a test can hand the *same* accept path a listener it
    /// already holds open (avoiding the bind-and-drop port race) or a scripted one that
    /// answers with the accept errors an fd ceiling produces, with no change to the
    /// production bind.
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
                )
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

    /// `None` while the endpoint is serving; `Some(cause)` once it is gone.
    ///
    /// The recorded cause is the ordinary answer, but the second branch is the one that
    /// matters: an accept thread that **vanished without speaking** — the panic the old
    /// `tiny_http` accept loop took at the fd ceiling — is reported too, so the liveness
    /// signal never depends on the loop exiting cleanly. A deliberate stop is not a death:
    /// both the flag and a handle already taken by [`shutdown`](Self::shutdown) say so.
    fn death(&self) -> Option<String> {
        if self.stop.load(Ordering::SeqCst) {
            return None;
        }
        let handle = lock(&self.handle);
        // Taken by `shutdown`: a stop already joined this loop, so there is nothing to
        // report and nothing left to ask.
        let handle = handle.as_ref()?;
        if let Some(cause) = lock(&self.death).clone() {
            return Some(cause);
        }
        handle
            .is_finished()
            .then(|| "the accept loop stopped unexpectedly".to_string())
    }

    /// How many connection handlers are live — each holds one thread and one socket, so
    /// this is the number an eviction has to bring back to its baseline.
    #[cfg(test)]
    fn live_connections(&self) -> usize {
        self.live.load(Ordering::SeqCst)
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

/// The accept loop: on a non-blocking listener, hand each accepted connection to a
/// detached handler, waking every `STOP_POLL` to honour the stop flag. Runs on its own
/// thread and contains no `unwrap`, `expect` or indexing — nothing here may panic the
/// thread the doorbell depends on.
///
/// Only a listener that is gone ends the loop ([`accept_is_fatal`]): every other accept
/// error — `EMFILE` at the process fd ceiling above all — backs off one `STOP_POLL` and
/// keeps accepting, because the pending connection waits in the listen backlog and the
/// endpoint answers again the moment the pressure passes. The exit drops the listener
/// **first** and only then records the cause, so an observer that rebinds on a death can
/// never race a listening fd that is still open.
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
            // A deliberate stop is not a death: leave the slot empty.
            return;
        }
        match listener.accept_conn() {
            Ok(stream) => {
                let routes = Arc::clone(routes);
                // Counted here, on the accept thread, so a connection is on the gauge from
                // the moment its fd exists rather than from whenever its handler is
                // scheduled. If the spawn fails, the closure — and with it the guard and
                // the stream — is dropped, which closes the fd and drops the count again.
                let gauge = ConnGauge::hold(Arc::clone(live));
                let _ = std::thread::Builder::new()
                    .name("afkd-webhook-conn".into())
                    .spawn(move || {
                        let _gauge = gauge;
                        serve_connection(stream, &routes, budget);
                    });
            }
            // No connection this window: loop and re-check the stop flag.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(STOP_POLL),
            // The listener itself is gone: the one thing that ends the loop.
            Err(e) if accept_is_fatal(&e) => break e.to_string(),
            // Everything else — including an error carrying no errno at all — is transient:
            // back off one `STOP_POLL` and keep accepting.
            Err(_) => std::thread::sleep(STOP_POLL),
        }
    };
    drop(listener);
    *lock(death) = Some(cause);
}

/// Holds one connection's slot on the live gauge for as long as it exists. The handler
/// declares it **before** the stream is consumed, so the socket's fd is closed before the
/// count falls — which is what makes the gauge an fd assertion and not merely a thread one.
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

/// The remaining-time clock one connection is served under: a single deadline for its
/// **whole** life, re-armed on the socket before every read and before the response.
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

    /// Arm `stream`'s read timeout with what is left, reporting whether there was any.
    fn arm_read(&self, stream: &TcpStream) -> bool {
        self.remaining()
            .is_some_and(|left| stream.set_read_timeout(Some(left)).is_ok())
    }

    /// The same for the write half, so a peer that never drains its receive window cannot
    /// park a handler on a 70-byte response.
    fn arm_write(&self, stream: &TcpStream) -> bool {
        self.remaining()
            .is_some_and(|left| stream.set_write_timeout(Some(left)).is_ok())
    }
}

/// Serve one connection: read its head and body under `budget`, answer, and close. Exactly
/// one request per connection (the response says `Connection: close`), which is what makes
/// the budget a bound on the connection's whole life.
fn serve_connection(stream: TcpStream, routes: &Routes, budget: Duration) {
    // A read timeout is meaningless on a non-blocking socket. Linux does not inherit
    // `O_NONBLOCK` across `accept`, but say so rather than depend on it.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let deadline = Deadline::new(budget);
    let mut reader = BufReader::new(stream);
    // A head that never completes gets no response at all and the socket is closed. That
    // silence IS the eviction: a half-sent request costs a peer a bounded thread and two
    // fds, not an unbounded one.
    let Some(head) = read_head(&mut reader, &deadline) else {
        return;
    };
    let status = match head {
        // A body that never completes is the same eviction as a head that never does.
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
    /// Over [`MAX_HEAD`], or with no request line at all: answer the uniform `404` rather
    /// than closing silently, so an oversized id is indistinguishable from a wrong one.
    Rejected,
}

/// How one head line ended.
enum LineRead {
    /// A complete `\n`-terminated line was appended.
    Line,
    /// The peer stopped speaking — EOF, a reset, or the budget ran out. No response.
    Gone,
    /// The head crossed [`MAX_HEAD`] without ending.
    TooLong,
}

/// Read the request head: lines until the blank one, never past [`MAX_HEAD`] bytes and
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
            .to_string();
        if line.is_empty() {
            // The blank line ends the head. A head that is *only* that blank line has no
            // request line to dispatch on.
            return Some(if lines.is_empty() {
                Head::Rejected
            } else {
                Head::Complete(lines)
            });
        }
        lines.push(line);
    }
}

/// Append one `\n`-terminated line to `raw`, re-arming the socket's read timeout with the
/// **remaining** budget before every fill. Reading through `fill_buf` rather than
/// `read_until` is what makes the deadline hold for a dribbling peer: `read_until` would
/// re-serve the same timeout to each of its internal reads, so a byte every
/// `timeout - ε` would never expire it.
fn read_head_line(
    reader: &mut BufReader<TcpStream>,
    deadline: &Deadline,
    raw: &mut Vec<u8>,
) -> LineRead {
    loop {
        if !deadline.arm_read(reader.get_ref()) {
            return LineRead::Gone;
        }
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // A timeout, a reset, or a dead peer: all the same eviction.
            Err(_) => return LineRead::Gone,
        };
        if available.is_empty() {
            return LineRead::Gone;
        }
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

/// What a request's `Content-Length` says about its body.
enum Length {
    /// Within [`MAX_BODY`]: this many bytes, 0 when absent.
    Bounded(usize),
    /// Over [`MAX_BODY`] — a `413`, decided before the id is looked at.
    Over,
    /// Present but not a number: a body that cannot be measured cannot be bounded.
    Unparseable,
}

/// The declared body length's verdict. Header names are matched case-insensitively, and
/// the **first** `Content-Length` decides.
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

/// Authenticate one request and decide its status, reading its body from `reader`. A
/// `POST`/`GET` to `/hook/<id>` whose `<id>` constant-time matches a registered id rings
/// that doorbell with the request and answers `200`; every other request — wrong method,
/// malformed path, or an unknown id — gets a uniform `404` (so the endpoint is not an
/// id-existence oracle); an oversize declared body is rejected `413` **before** the id is
/// matched (see [`MAX_BODY`]), so the cap is not an oracle either.
///
/// The declared body is read after the `/hook/` prefix is stripped and **before** the id is
/// matched, for every request that got that far, so whether the server waits on a body
/// does not depend on the id. `None` when the peer stopped before its body was complete:
/// no response, as for a half-sent head.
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
    // Strip any query string, then take the id after the `/hook/` prefix. Nothing is
    // percent-decoded: the id is matched exactly as it was sent.
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let Some(candidate) = path.strip_prefix("/hook/").filter(|id| !id.is_empty()) else {
        return Some(404);
    };
    let body = read_body(reader, deadline, length)?;
    let request = WebhookRequest {
        method: method.to_string(),
        path: query.map_or_else(|| "/hook/***".to_string(), |q| format!("/hook/***?{q}")),
        body: String::from_utf8_lossy(&body).into_owned(),
        headers: header_map(headers),
    };
    Some(if dispatch(routes, candidate, request) {
        200
    } else {
        404
    })
}

/// Read exactly `length` body bytes, re-arming the read timeout with the connection's
/// **remaining** budget before every fill, as the head is read. `None` when the peer stopped
/// short: EOF, a reset, or the budget ran out.
fn read_body(
    reader: &mut BufReader<TcpStream>,
    deadline: &Deadline,
    length: usize,
) -> Option<Vec<u8>> {
    let mut body = Vec::with_capacity(length);
    while body.len() < length {
        if !deadline.arm_read(reader.get_ref()) {
            return None;
        }
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if available.is_empty() {
            return None;
        }
        let take = available.len().min(length - body.len());
        body.extend_from_slice(&available[..take]);
        reader.consume(take);
    }
    Some(body)
}

/// The request's headers as a request value carries them: by lower-cased name, each value
/// trimmed, a repeated header's values joined with `", "` in the order sent. A line with no
/// `:` is not a header and is skipped.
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
            .or_insert_with(|| value.to_string());
    }
    map
}

/// Write the whole response: a status line, an empty entity, and `Connection: close` —
/// the doorbell answers one request per connection and never keeps it alive.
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

/// Close the connection the way nginx and Apache do: shut the write half, then read and
/// **discard** whatever is still arriving until EOF, [`MAX_BODY`] bytes, or the deadline.
///
/// Closing a socket that still has unread data in its receive queue makes Linux send an
/// RST, which destroys the response we just wrote — for exactly the clients that matter, a
/// forge posting a JSON body. What is left to discard is what arrives **past** the declared
/// body — a peer that sent more than its `Content-Length`, a chunked body nobody decodes,
/// or the body of a request refused before it was read. The discard runs strictly
/// **after** the response is written and the write half is closed, so none of it can reach
/// a decision, be matched, logged, or influence the status.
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

/// Ring the doorbell of the registered id that constant-time matches `candidate` with
/// `request`, returning whether one did. The match is [`ct_eq`], not a `HashMap` lookup,
/// so a near-miss cannot be recovered byte-by-byte through a timing oracle.
///
/// The request **replaces** any the id still holds, and a ring already pending is the
/// ring for it (see [`Doorbell`]): however many arrive while a run is in flight, the id
/// retains one request and one ring.
fn dispatch(routes: &Routes, candidate: &str, request: WebhookRequest) -> bool {
    let map = read_lock(routes);
    for (id, route) in map.iter() {
        if ct_eq(id.as_bytes(), candidate.as_bytes()) {
            *lock(&route.bell.latest) = Some(request);
            // A receiver gone (the trigger dropped) is harmless — the id would have been
            // unregistered; treat it as "not delivered".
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
        /// Hand the loop this connection — the server half of a real loopback pair whose
        /// client half the test keeps.
        Conn(TcpStream),
        /// Fail with this errno.
        Err(i32),
        /// Panic, reproducing the `unwrap`-on-`try_clone` the vendored server took at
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
    /// never dropped and re-bound. That closes two races the old probe-and-drop shape had:
    /// a sibling test could not steal the freed port before the registry re-bound it
    /// (bind-and-drop), and a POST can no longer race an unbound socket, since the socket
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
        /// Install a server built over a listener the test holds live (or a scripted one),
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

    /// Send a raw `POST /hook/<id>` over a fresh TCP connection and return the response
    /// status line (dependency-free, like a minimal test stub).
    fn post(addr: SocketAddr, path: &str) -> String {
        raw_request(
            addr,
            &format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"),
        )
    }

    /// Send `raw` bytes and return the first line of the response. Reads exactly that line,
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
        status.trim_end().to_string()
    }

    /// Send `raw` over an already-connected socket and return the first response line.
    fn raw_on(stream: &TcpStream, raw: &str) -> String {
        (&*stream).write_all(raw.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut status = String::new();
        let _ = BufReader::new(stream).read_line(&mut status);
        status.trim_end().to_string()
    }

    /// Block until the server closes `peer`, returning how long that took. Panics if the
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

    /// Poll `ready` until it holds, or panic after `within` — the deterministic stand-in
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

    /// Take the next delivery on a background thread and give up after `within`. Every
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

    /// Wait for the next delivery, returning whether it ran. `next_delivery` blocks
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
    fn a_matching_post_runs_the_registered_id() {
        let mut bound = bound(&["alpha-long-secret", "beta-long-secret"]);
        let alpha = bound.source(0);
        let stop = StopToken::new();

        // The registry is already armed over its held listener, so block on alpha's
        // source on a background thread and POST its id — no wait for a background bind.
        let a = std::thread::spawn({
            let stop = stop.clone();
            move || drain_for_run(alpha.as_ref(), &stop)
        });
        let status = post(bound.addr, "/hook/alpha-long-secret");
        assert!(status.contains("200"), "matching id → 200, got {status:?}");
        assert!(a.join().unwrap(), "the matching id's source ran");

        stop.stop();
        bound.registry.shutdown();
    }

    #[test]
    fn an_unknown_id_is_404_and_does_not_run() {
        let mut bound = bound(&["known-long-secret"]);
        let known = bound.source(0);
        let stop = StopToken::new();

        // The registry is armed over its held listener; keep a source blocked (it will
        // not run on a wrong id) while we probe, then drain it on stop.
        let armer = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let _ = known.next_delivery(&stop);
            }
        });
        let status = post(bound.addr, "/hook/wrong-secret");
        assert!(status.contains("404"), "unknown id → 404, got {status:?}");
        // Also a wrong method / malformed path is 404.
        assert!(raw_request(bound.addr, "GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").contains("404"));

        stop.stop();
        armer.join().unwrap();
        bound.registry.shutdown();
    }

    #[test]
    fn a_reload_rebuild_of_a_live_id_keeps_its_route_and_its_doorbell() {
        // The reload shape: `build_reload` constructs EVERY service's trigger (so the
        // running service's id is registered a second time) and then drops the builds it
        // does not hand the supervisor (an unchanged service). Neither half may disturb the
        // running registration: not the second `register` (it used to evict the live sender,
        // disconnecting the running trigger) and not the drop (it used to take the id out of
        // the table, 404ing every later request).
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
    fn an_id_change_across_a_reload_hands_the_route_over_at_the_restart() {
        // A reload that EDITS the id: the rebuild registers the new id while the running
        // instance still holds the old one (its recipe is staged, not adopted, ADR-0028), so
        // both route until the restart swaps the spec and drops the old registration.
        let mut bound = bound(&["old-id-long-secret"]);
        let old = bound.source(0);
        let staged = bound.registry.register("new-id-long-secret");
        let stop = StopToken::new();

        // Before the restart the old id still runs the still-running instance.
        let ran = std::thread::spawn({
            let stop = stop.clone();
            move || drain_for_run(old.as_ref(), &stop)
        });
        assert!(post(bound.addr, "/hook/old-id-long-secret").contains("200"));
        assert!(ran.join().unwrap(), "the old id runs the live instance");
        // `drain_for_run` returned, so the old registration is dropped here: the restart's
        // `rearm` swap, which drops the old spec and adopts the staged one.
        assert!(
            post(bound.addr, "/hook/old-id-long-secret").contains("404"),
            "the edited-away id stops matching once its instance is gone"
        );

        // And the new id, staged through the reload, runs once it arms.
        let adopted = std::thread::spawn({
            let stop = stop.clone();
            move || drain_for_run(staged.as_ref(), &stop)
        });
        assert!(post(bound.addr, "/hook/new-id-long-secret").contains("200"));
        assert!(adopted.join().unwrap(), "the new id runs the adopted spec");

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
    fn shutdown_joins_cleanly_without_arming() {
        // A registry that never armed has no accept thread — shutdown is a no-op. The
        // probe is dropped only to mint a plausible address; nobody ever binds it, so
        // there is no bind-and-drop race to lose.
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let registry = WebhookRegistry::new(addr);
        registry.shutdown(); // must not panic or hang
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
    fn the_query_string_is_stripped_and_get_is_accepted() {
        // Both audit-verified conveniences, over an id that is not a tidy ASCII word: a
        // 64-hex-character secret with a query string, and a bare GET.
        const ID: &str = "b7c1f0a94e2d8c3b5a6f7e8d9c0b1a2f3e4d5c6b7a8998776655443322110ff2";
        let bound = bound(&[ID]);
        assert!(
            post(bound.addr, &format!("/hook/{ID}?source=forge&run=42")).contains("200"),
            "the query string is stripped before the id is matched"
        );
        assert!(
            raw_request(
                bound.addr,
                &format!("GET /hook/{ID} HTTP/1.1\r\nHost: x\r\n\r\n"),
            )
            .contains("200"),
            "GET rings the doorbell too"
        );
        bound.registry.shutdown();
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
            (
                "a wrong id of a different length",
                "/hook/short".to_string(),
            ),
            ("an empty id", "/hook/".to_string()),
            ("the bare root", "/".to_string()),
            (
                "an 8000-character id",
                format!("/hook/{}", "a".repeat(8000)),
            ),
            (
                "an id past the head cap",
                format!("/hook/{past_the_head_cap}"),
            ),
            ("a traversal-shaped path", format!("/hook/{ID}/../{ID}")),
            ("a unicode id", "/hook/日本語-秘密-ключ-🔑".to_string()),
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
    /// string, a repeated header, a header name in mixed case, and a JSON body of CRLF and
    /// unicode lines sized exactly by its `Content-Length` in bytes.
    const RICH_BODY: &str =
        "{\"ref\": \"refs/heads/main\",\r\n \"msg\": \"fix ünï 日本 — it's \\\"done\\\"\"}\r\n";

    fn rich_post(target: &str) -> String {
        format!(
            "POST {target} HTTP/1.1\r\nHost: git.example\r\nX-Forge-Event: push\r\nAccept: text/plain\r\naccept:  application/json \r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{RICH_BODY}",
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
                    ("x-forge-event".into(), "push".into()),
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

    #[test]
    fn posts_while_nothing_consumes_deliver_the_last_once() {
        // Over HTTP: three posts land while the trigger is busy running; the next read is
        // one delivery of the third.
        const ID: &str = "latest-long-secret";
        let mut bound = bound(&[ID]);
        let source = Arc::new(bound.source(0));
        for n in 1..=3 {
            let body = format!("push #{n} — 日本");
            let status = raw_request(
                bound.addr,
                &format!(
                    "POST /hook/{ID} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert!(status.contains("200"), "post {n}: {status:?}");
        }
        let stop = StopToken::new();
        let DeliveryOutcome::Delivered(request) =
            next_delivery_within(&source, &stop, Duration::from_secs(5))
        else {
            panic!("the burst delivers");
        };
        assert_eq!(request.body, "push #3 — 日本");
        stop.stop();
        bound.registry.shutdown();
    }

    #[test]
    fn headers_fold_by_lowercased_name_in_the_order_sent() {
        let lines: Vec<String> = [
            "X-Hub-Signature-256: sha256=abc",
            "Accept: text/plain",
            "not a header",
            "ACCEPT:application/json  ",
            "X-Empty:",
            "X-Title: ünï: 日本 — colon: inside",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            header_map(&lines),
            BTreeMap::from([
                ("accept".into(), "text/plain, application/json".into()),
                ("x-empty".into(), String::new()),
                ("x-hub-signature-256".into(), "sha256=abc".into()),
                ("x-title".into(), "ünï: 日本 — colon: inside".into()),
            ])
        );
        assert!(header_map(&[]).is_empty());
    }
}
