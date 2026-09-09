//! A **multi-request** loopback HTTP fake for the vendor-trigger e2e suites.
//!
//! The single-request `Stub` inside `gitea/src/client.rs` serves exactly one
//! request and joins; the polling binary, by contrast, hits its forge many times
//! (a `current_user` resolve, then a `list_issues` poll every `poll_interval`,
//! then the claim's `PATCH`/`POST`/re-read, then the lifecycle calls). This
//! responder therefore **accepts in a loop** on a background thread and answers
//! every request from a small, ordered routing table — a default `200 []` for any
//! unmatched poll — while recording each captured request for assertions.
//!
//! It is dependency-free (raw [`TcpListener`], matching the style already in
//! `gitea/src/client.rs`), binds `127.0.0.1:0` so it never collides, and shuts
//! its accept loop down when dropped. Every response carries `Connection: close`
//! so each request rides its own connection — no keep-alive parsing, and `ureq`'s
//! agent simply reopens for the next call.
// A `tests/common` module is compiled **into every integration-test binary in the
// crate**, so a helper only some of those binaries use reads as dead in the others.
// The allow is per-file rather than per-item because that membership changes with
// every test file added or removed.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the loopback saw on the wire for one request.
#[derive(Clone, Debug)]
pub(crate) struct Captured {
    /// The HTTP method (`GET`/`POST`/`PATCH`/`DELETE`).
    pub method: String,
    /// The request target (`path?query`).
    pub target: String,
    /// The request body (empty when none).
    pub body: String,
    /// The request headers, as `(name, value)` pairs in wire order. Names are
    /// kept verbatim; a test that cares about case matches accordingly.
    pub headers: Vec<(String, String)>,
}

impl Captured {
    /// The path with any `?query` stripped.
    pub(crate) fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
}

/// One routing rule: an exact `(method, path)` match answered with `status`+`body`,
/// after `delay` (`ZERO` for every route but a deliberately slow one).
/// Rules are tried in registration order; the first match wins.
struct Route {
    method: String,
    path: String,
    status: u16,
    body: String,
    delay: Duration,
}

/// The ordered routing table plus the default answer for an unmatched request.
#[derive(Default)]
struct Router {
    routes: Vec<Route>,
    default_body: String,
}

impl Router {
    fn respond(&self, method: &str, path: &str) -> (u16, String, Duration) {
        for r in &self.routes {
            if r.method == method && r.path == path {
                return (r.status, r.body.clone(), r.delay);
            }
        }
        (200, self.default_body.clone(), Duration::ZERO)
    }
}

/// A running loopback forge. Dropping it stops the accept loop.
pub(crate) struct Loopback {
    base: String,
    port: u16,
    captured: Arc<Mutex<Vec<Captured>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Builds a [`Loopback`] with a scripted routing table before it starts serving.
#[derive(Default)]
pub(crate) struct LoopbackBuilder {
    router: Router,
}

impl LoopbackBuilder {
    /// Answer `GET path` (query-stripped, exact) with `200` and the JSON `body`.
    pub(crate) fn get(self, path: &str, body: &str) -> Self {
        self.route("GET", path, 200, body)
    }

    /// Answer `POST path` with `200` and `body`.
    pub(crate) fn post(self, path: &str, body: &str) -> Self {
        self.route("POST", path, 200, body)
    }

    /// Answer `PATCH path` with `200` and `body`.
    pub(crate) fn patch(self, path: &str, body: &str) -> Self {
        self.route("PATCH", path, 200, body)
    }

    /// Answer `PUT path` with `200` and `body`.
    pub(crate) fn put(self, path: &str, body: &str) -> Self {
        self.route("PUT", path, 200, body)
    }

    /// Answer `DELETE path` with `200` and `body`.
    pub(crate) fn delete(self, path: &str, body: &str) -> Self {
        self.route("DELETE", path, 200, body)
    }

    /// Answer `GET path` with `200` and `body`, but only after `delay` — a vendor call
    /// that visibly takes time, so a state covering the wait for it can be observed on a
    /// real screen rather than inferred.
    pub(crate) fn get_slow(mut self, path: &str, body: &str, delay: Duration) -> Self {
        self.router.routes.push(Route {
            method: "GET".to_string(),
            path: path.to_string(),
            status: 200,
            body: body.to_string(),
            delay,
        });
        self
    }

    /// Answer `method path` with an explicit `status` and `body` (for error paths).
    pub(crate) fn route(mut self, method: &str, path: &str, status: u16, body: &str) -> Self {
        self.router.routes.push(Route {
            method: method.to_string(),
            path: path.to_string(),
            status,
            body: body.to_string(),
            delay: Duration::ZERO,
        });
        self
    }

    /// The body served for any request no route matched (defaults to `[]`).
    pub(crate) fn default_body(mut self, body: &str) -> Self {
        self.router.default_body = body.to_string();
        self
    }

    /// Bind `127.0.0.1:0` and start the accept loop.
    pub(crate) fn start(mut self) -> Loopback {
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
        // The loopback's own base URL, substituted for the `{{BASE}}` token in any
        // routed reply body so a stub can hand back a URL pointing at itself (the
        // port is only known after the bind above — see `handle_conn`).
        let self_base = Arc::new(format!("http://127.0.0.1:{port}"));
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if shut.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = conn else { continue };
                let router = Arc::clone(&router);
                let cap = Arc::clone(&cap);
                let self_base = Arc::clone(&self_base);
                // One request per connection (Connection: close), handled off-thread
                // so a concurrent poll + unit call never serialize behind each other.
                std::thread::spawn(move || handle_conn(stream, &router, &cap, &self_base));
            }
        });

        Loopback {
            base: format!("http://127.0.0.1:{port}"),
            port,
            captured,
            shutdown,
            handle: Some(handle),
        }
    }
}

/// Read one request off `stream`, record it, and write the routed response.
/// `self_base` is the loopback's own base URL, substituted for the `{{BASE}}`
/// token in the routed reply body.
fn handle_conn(
    mut stream: TcpStream,
    router: &Router,
    captured: &Mutex<Vec<Captured>>,
    self_base: &str,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut start = String::new();
    if reader.read_line(&mut start).is_err() || start.is_empty() {
        return;
    }
    let mut parts = start.trim_end().split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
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
    let (status, reply_body, delay) = router.respond(&method, path);
    // A deliberately slow route: hold the connection open before answering, so the client
    // is genuinely blocked on the vendor rather than the test sleeping beside it.
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
    // Let a stub hand back a URL that points at this very loopback: the port is
    // only known post-bind, so the routed body carries a `{{BASE}}` placeholder we
    // resolve here.
    let reply_body = reply_body.replace("{{BASE}}", self_base);
    let reason = if status == 200 { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{reply_body}",
        reply_body.len()
    );
    // Record the request before releasing the client (matching this function's
    // doc contract): the client cannot receive the response until
    // `write_all`/`flush` runs, which is sequenced after this mutex-guarded push,
    // so any request whose response the client has seen is guaranteed present in
    // `captured` by the time `drive()` returns.
    captured
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(Captured {
            method,
            target,
            body: String::from_utf8_lossy(&body).into_owned(),
            headers,
        });
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

impl Loopback {
    /// A fresh builder for a scripted loopback.
    pub(crate) fn builder() -> LoopbackBuilder {
        LoopbackBuilder::default()
    }

    /// The base URL (`http://127.0.0.1:PORT`) to point a trigger's `base_url` at.
    pub(crate) fn base_url(&self) -> &str {
        &self.base
    }

    /// A snapshot of every request captured so far.
    pub(crate) fn captured(&self) -> Vec<Captured> {
        self.captured
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Whether any captured request matches `method` and whose path contains
    /// `path_contains` — the assertion the forge e2e leans on.
    pub(crate) fn saw(&self, method: &str, path_contains: &str) -> bool {
        self.captured()
            .iter()
            .any(|c| c.method == method && c.path().contains(path_contains))
    }

    /// Whether any captured request matches `method`, path, and whose body
    /// contains `body_contains` (e.g. a claim `PATCH` carrying the assignee).
    pub(crate) fn saw_body(&self, method: &str, path_contains: &str, body_contains: &str) -> bool {
        self.captured().iter().any(|c| {
            c.method == method && c.path().contains(path_contains) && c.body.contains(body_contains)
        })
    }

    /// Whether any captured request matches `method` and path, and carries a
    /// header named `header_name` (case-insensitive) whose value contains
    /// `value_contains` — the assertion the OAuth-header download test leans on.
    pub(crate) fn saw_header(
        &self,
        method: &str,
        path_contains: &str,
        header_name: &str,
        value_contains: &str,
    ) -> bool {
        self.captured().iter().any(|c| {
            c.method == method
                && c.path().contains(path_contains)
                && c.headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case(header_name) && value.contains(value_contains)
                })
        })
    }

    /// Poll until [`saw`](Self::saw) holds or `budget` elapses; returns whether it did.
    pub(crate) fn wait_saw(&self, method: &str, path_contains: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            if self.saw(method, path_contains) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// [`wait_saw`](Self::wait_saw) for [`saw_body`](Self::saw_body): the shape a test
    /// needs when the request it is waiting on shares a route with earlier ones and is
    /// told apart only by what it carries.
    pub(crate) fn wait_saw_body(
        &self,
        method: &str,
        path_contains: &str,
        body_contains: &str,
        budget: Duration,
    ) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            if self.saw_body(method, path_contains, body_contains) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Wake the blocked `accept` so the loop observes the shutdown flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
