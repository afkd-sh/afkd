//! Shared scaffolding for the GitHub **integration** suite (`forge_lifecycle.rs`):
//! a crate-local **multi-request loopback forge** plus the small `Clock` /
//! `StepsRunner` doubles needed to drive the real trigger's `drive()` loop.
//!
//! Why a fresh loopback here: the single-request `Stub` in `github/src/client.rs`
//! is `#[cfg(test)]` (in-src) and serves exactly one request, and the
//! `cli/tests/common/loopback.rs` responder does not cross the crate boundary
//! (Rust integration-test helpers are per-crate). Driving the trigger's whole
//! poll → claim → re-read → lifecycle flow over the **real** `Github` HTTP client
//! needs a responder that answers many requests, so a small one lives here — pure
//! test scaffolding, dependency-free `TcpListener`, matching the in-src `Stub`.
// A `tests/common` module is compiled **into every integration-test binary in the
// crate**, so a helper only some of those binaries use reads as dead in the others.
// The allow is per-file rather than per-item because that membership changes with
// every test file added or removed.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::context::RunContext;
use afkd_engine::report::{ReportHandle, Reporter};
use afkd_engine::signal::Signal;
use afkd_engine::step::StepsRunner;
use afkd_engine::sync::StopToken;

/// One captured request: method, target (`path?query`), and body.
#[derive(Clone, Debug)]
pub(crate) struct Captured {
    pub method: String,
    pub target: String,
    pub body: String,
}

impl Captured {
    pub(crate) fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
}

struct Route {
    method: String,
    path: String,
    status: u16,
    body: String,
}

#[derive(Default)]
struct Router {
    routes: Vec<Route>,
    default_body: String,
}

/// A running loopback forge answering the real `Gitea` client's requests.
pub(crate) struct Forge {
    base: String,
    port: u16,
    captured: Arc<Mutex<Vec<Captured>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Builder for a scripted [`Forge`].
#[derive(Default)]
pub(crate) struct ForgeBuilder {
    router: Router,
}

impl ForgeBuilder {
    pub(crate) fn get(self, path: &str, body: &str) -> Self {
        self.route("GET", path, 200, body)
    }
    pub(crate) fn post(self, path: &str, body: &str) -> Self {
        self.route("POST", path, 200, body)
    }
    pub(crate) fn patch(self, path: &str, body: &str) -> Self {
        self.route("PATCH", path, 200, body)
    }
    pub(crate) fn delete(self, path: &str, body: &str) -> Self {
        self.route("DELETE", path, 200, body)
    }
    pub(crate) fn route(mut self, method: &str, path: &str, status: u16, body: &str) -> Self {
        self.router.routes.push(Route {
            method: method.to_string(),
            path: path.to_string(),
            status,
            body: body.to_string(),
        });
        self
    }
    pub(crate) fn default_body(mut self, body: &str) -> Self {
        self.router.default_body = body.to_string();
        self
    }

    pub(crate) fn start(mut self) -> Forge {
        if self.router.default_body.is_empty() {
            self.router.default_body = "[]".to_string();
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let router = Arc::new(self.router);
        let cap = Arc::clone(&captured);
        let shut = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if shut.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = conn else { continue };
                let router = Arc::clone(&router);
                let cap = Arc::clone(&cap);
                std::thread::spawn(move || handle_conn(stream, &router, &cap));
            }
        });
        Forge {
            base: format!("http://127.0.0.1:{port}"),
            port,
            captured,
            shutdown,
            handle: Some(handle),
        }
    }
}

fn handle_conn(mut stream: TcpStream, router: &Router, captured: &Mutex<Vec<Captured>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut start = String::new();
    if reader.read_line(&mut start).is_err() || start.is_empty() {
        return;
    }
    let mut parts = start.trim_end().split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    let path = target.split('?').next().unwrap_or("");
    let (status, reply) = {
        let mut found = None;
        for r in &router.routes {
            if r.method == method && r.path == path {
                found = Some((r.status, r.body.clone()));
                break;
            }
        }
        found.unwrap_or((200, router.default_body.clone()))
    };
    let reason = if status == 200 { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    // Record the request before releasing the client: the client cannot receive
    // the response until `write_all`/`flush` runs, which is sequenced after this
    // mutex-guarded push, so any request whose response the client has seen is
    // guaranteed present in `captured` by the time `drive()` returns.
    captured
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(Captured {
            method,
            target,
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

impl Forge {
    pub(crate) fn builder() -> ForgeBuilder {
        ForgeBuilder::default()
    }
    pub(crate) fn base_url(&self) -> &str {
        &self.base
    }
    pub(crate) fn captured(&self) -> Vec<Captured> {
        self.captured
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub(crate) fn saw(&self, method: &str, path_contains: &str) -> bool {
        self.captured()
            .iter()
            .any(|c| c.method == method && c.path().contains(path_contains))
    }
    pub(crate) fn saw_body(&self, method: &str, path_contains: &str, body_contains: &str) -> bool {
        self.captured().iter().any(|c| {
            c.method == method && c.path().contains(path_contains) && c.body.contains(body_contains)
        })
    }
    /// Poll until [`saw`](Self::saw) holds or `budget` elapses.
    pub(crate) fn wait_saw(&self, method: &str, path_contains: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            if self.saw(method, path_contains) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Forge {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// A `Clock` that hands out a scripted queue of wait outcomes (the engine's
/// `FakeClock` is `#[cfg(test)]`, so a small local one lives here).
pub(crate) struct ScriptClock {
    ticks: Mutex<VecDeque<WaitOutcome>>,
}

impl ScriptClock {
    /// A clock that yields `outcomes` in order, then `Interrupted` forever.
    pub(crate) fn new(outcomes: impl IntoIterator<Item = WaitOutcome>) -> Self {
        Self {
            ticks: Mutex::new(outcomes.into_iter().collect()),
        }
    }
    /// One `Elapsed` (a single poll) then `Interrupted`.
    pub(crate) fn one_poll() -> Self {
        Self::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted])
    }
}

impl Clock for ScriptClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn wait(&self, _dur: Duration, _stop: &StopToken) -> WaitOutcome {
        self.ticks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
            .unwrap_or(WaitOutcome::Interrupted)
    }
}

/// A `StepsRunner` that returns a scripted queue of `Signal`s and records the
/// contexts it was handed (so a test can assert the run's env/scratch).
pub(crate) struct ScriptRunner {
    signals: Mutex<VecDeque<Signal>>,
    seen: Mutex<Vec<RunContext>>,
}

impl ScriptRunner {
    pub(crate) fn new(signals: impl IntoIterator<Item = Signal>) -> Self {
        Self {
            signals: Mutex::new(signals.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }
    /// A runner whose single fire proceeds cleanly.
    pub(crate) fn proceeding() -> Self {
        Self::new([Signal::Proceed])
    }
    pub(crate) fn seen(&self) -> Vec<RunContext> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl StepsRunner for ScriptRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(base.clone());
        self.signals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
            .unwrap_or(Signal::Proceed)
    }
    fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
        self.run_once(base)
    }
}

/// A `Reporter` recording each tagged event (the trigger raises its own poll/claim
/// diagnostics as `service_error` signals).
#[derive(Default)]
pub(crate) struct RecordingReporter(Mutex<Vec<String>>);

impl RecordingReporter {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// A [`ReportHandle`] bound to service `svc` that forwards into this recorder.
    pub(crate) fn handle(self: &Arc<Self>, svc: &str) -> ReportHandle {
        ReportHandle::new(Arc::clone(self) as Arc<dyn Reporter>, svc)
    }
    pub(crate) fn events(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
    /// Whether any recorded event starts with `prefix` (e.g. `service_error:`).
    pub(crate) fn saw(&self, prefix: &str) -> bool {
        self.events().iter().any(|e| e.starts_with(prefix))
    }
    fn push(&self, s: String) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(s);
    }
}

impl Reporter for RecordingReporter {
    fn service_armed(&self, _: &str) {}
    fn service_paused(&self, _: &str, _: bool) {}
    fn service_stopping(&self, _: &str) {}
    fn fire_started(&self, _: &str) {}
    fn step_entered(&self, _: &str, _: &str) {}
    fn fire_ok(&self, _: &str, _: Duration) {}
    fn fire_failed(&self, s: &str, r: &str, _: Duration) {
        self.push(format!("fire_failed:{s}:{r}"));
    }
    fn agent_finished(&self, _: &str, _: Option<u32>, _: Option<u64>, _: Option<f64>) {}
    fn service_error(&self, s: &str, r: &str) {
        self.push(format!("service_error:{s}:{r}"));
    }
    fn service_crashed(&self, s: &str, r: &str) {
        self.push(format!("service_crashed:{s}:{r}"));
    }
}
