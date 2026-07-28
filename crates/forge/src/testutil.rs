//! The test scaffolding the vendor suites share: a **multi-request loopback forge**
//! they drive their real HTTP clients against, and the **review-thread fixture** the
//! brief assertions on either side of the vendor boundary read.
//!
//! Each vendor's in-src `Stub` is `#[cfg(test)]` and answers exactly one request, and
//! a `tests/common` helper cannot cross a crate boundary — so driving a trigger's
//! whole poll → claim → re-read → lifecycle flow over the **real** client needs a
//! responder that answers many requests and outlives one crate. It is pure test
//! scaffolding: a dependency-free [`TcpListener`] on loopback, a first-match router,
//! and a capture log.
//!
//! Vendor-blind by construction — it knows about HTTP methods, paths and bodies, and
//! names no forge concept — so the same responder serves gitea, github and gitlab.
//!
//! ```no_run
//! # use afkd_forge::testutil::Forge;
//! let forge = Forge::builder()
//!     .get("/api/v1/user", r#"{"login":"bot"}"#)
//!     .default_body("[]")
//!     .start();
//! let base = forge.base_url(); // point the real client here
//! assert!(!forge.saw("GET", "/api/v1/user")); // nothing asked yet
//! ```
// Test scaffolding: a bind or a stream clone that fails has no recovery worth
// writing, and the crate-wide `deny` exists for the production paths.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::feedback::FeedbackItem;

/// One review thread, adversarial on purpose: a multi-line body with an indented
/// code block and trailing whitespace, a non-ASCII handle, and a wide-CJK + emoji
/// body that carries its own `**` markup.
///
/// Both forges' PR briefs are rendered by [`crate::feedback::pr_brief`], so the
/// brief each vendor writes through its own `scratch_layout` is asserted against
/// that renderer over **this** thread rather than against a hand-written string per
/// vendor — the two surfaces read one value, and its literal shape is pinned once,
/// in `feedback`'s own tests.
pub fn review_thread() -> Vec<FeedbackItem> {
    [
        (
            "alice",
            "this breaks the retry path when the token expires\n\n    let x = 1;\n  ",
        ),
        (
            "bob-döner",
            "disagree — the retry path already handles that, see #412",
        ),
        (
            "陳大文",
            "看起来不对 🚨 — the **bold** claim in §2 is wrong",
        ),
    ]
    .into_iter()
    .map(|(author, body)| FeedbackItem {
        author: author.to_string(),
        body: body.to_string(),
    })
    .collect()
}

/// One captured request: method, target (`path?query`), headers, and body.
#[derive(Clone, Debug)]
pub struct Captured {
    /// The HTTP method, verbatim from the request line.
    pub method: String,
    /// The request target — `path?query`, verbatim.
    pub target: String,
    /// The request's header lines, each `name: value` verbatim in arrival order —
    /// so the credential and content type a client stamps are assertable.
    pub headers: Vec<String>,
    /// The request body, lossily decoded (a client that sends non-UTF-8 is not a
    /// case any vendor exercises).
    pub body: String,
}

impl Captured {
    /// The target's path, with any query string dropped.
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    /// The value of header `name`, matched case-insensitively (HTTP header names
    /// are), with the value's own case preserved — a token's case matters.
    pub fn header(&self, name: &str) -> Option<String> {
        let want = format!("{}:", name.to_ascii_lowercase());
        self.headers.iter().find_map(|h| {
            if h.to_ascii_lowercase().starts_with(&want) {
                Some(h[want.len()..].trim().to_string())
            } else {
                None
            }
        })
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

/// A running loopback forge answering a real vendor client's requests.
pub struct Forge {
    base: String,
    port: u16,
    captured: Arc<Mutex<Vec<Captured>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Builder for a scripted [`Forge`]. Routes are matched **first-registered-first**,
/// so a route added earlier shadows a later one on the same `(method, path)`.
#[derive(Default)]
pub struct ForgeBuilder {
    router: Router,
}

impl ForgeBuilder {
    /// Answer `GET path` with `200` and `body`.
    pub fn get(self, path: &str, body: &str) -> Self {
        self.route("GET", path, 200, body)
    }
    /// Answer `POST path` with `200` and `body`.
    pub fn post(self, path: &str, body: &str) -> Self {
        self.route("POST", path, 200, body)
    }
    /// Answer `PATCH path` with `200` and `body`.
    pub fn patch(self, path: &str, body: &str) -> Self {
        self.route("PATCH", path, 200, body)
    }
    /// Answer `DELETE path` with `200` and `body`.
    pub fn delete(self, path: &str, body: &str) -> Self {
        self.route("DELETE", path, 200, body)
    }
    /// Answer `method path` with `status` and `body` — the general form the
    /// status-carrying routes (a 404, a 422) go through.
    pub fn route(mut self, method: &str, path: &str, status: u16, body: &str) -> Self {
        self.router.routes.push(Route {
            method: method.to_string(),
            path: path.to_string(),
            status,
            body: body.to_string(),
        });
        self
    }
    /// The `200` body every unrouted request falls through to (`[]` if unset).
    pub fn default_body(mut self, body: &str) -> Self {
        self.router.default_body = body.to_string();
        self
    }

    /// Bind an ephemeral loopback port and start answering. The listener thread
    /// lives until the returned [`Forge`] is dropped.
    pub fn start(mut self) -> Forge {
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
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let trimmed = line.trim_end().to_string();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
        headers.push(trimmed);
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
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

impl Forge {
    /// A builder for a scripted forge.
    pub fn builder() -> ForgeBuilder {
        ForgeBuilder::default()
    }
    /// The `http://127.0.0.1:<port>` base a real client is pointed at.
    pub fn base_url(&self) -> &str {
        &self.base
    }
    /// Every request answered so far, in arrival order.
    pub fn captured(&self) -> Vec<Captured> {
        self.captured
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// Whether some captured request used `method` and had `path_contains` in its path.
    pub fn saw(&self, method: &str, path_contains: &str) -> bool {
        self.captured()
            .iter()
            .any(|c| c.method == method && c.path().contains(path_contains))
    }
    /// [`saw`](Self::saw), additionally requiring `body_contains` in the request body.
    pub fn saw_body(&self, method: &str, path_contains: &str, body_contains: &str) -> bool {
        self.captured().iter().any(|c| {
            c.method == method && c.path().contains(path_contains) && c.body.contains(body_contains)
        })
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

#[cfg(test)]
mod tests {
    //! The vendor suites drive this responder only *indirectly* (through a real
    //! client), so its own routing/capture contract is pinned here.
    use super::*;
    use std::io::BufWriter;

    /// Send one request (with `headers` as extra `name: value` lines) over a fresh
    /// connection and return `(status line, body)`.
    fn request(
        forge: &Forge,
        method: &str,
        target: &str,
        headers: &[&str],
        body: &str,
    ) -> (String, String) {
        let addr = forge.base_url().trim_start_matches("http://").to_string();
        let stream = TcpStream::connect(addr).expect("connect");
        {
            let mut w = BufWriter::new(stream.try_clone().expect("clone"));
            let extra: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
            write!(
                w,
                "{method} {target} HTTP/1.1\r\nHost: x\r\n{extra}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .expect("write request");
        }
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).expect("status line");
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("header");
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:") {
                len = rest.trim().parse().unwrap_or(0);
            }
        }
        let mut reply = vec![0u8; len];
        reader.read_exact(&mut reply).expect("body");
        (
            status.trim_end().to_string(),
            String::from_utf8_lossy(&reply).into_owned(),
        )
    }

    #[test]
    fn the_loopback_forge_answers_a_scripted_route_and_captures_the_request() {
        // The four shapes a vendor suite actually leans on, over one live socket:
        // a query string that must not leak into the routed path, a unicode JSON
        // body that must round-trip byte-exact, a non-200 route, and the default
        // fall-through for anything unrouted.
        let unicode = r#"{"title":"修复 — naïve ✨","body":"multi\nline"}"#;
        let forge = Forge::builder()
            .get("/api/v1/issues", r#"[{"number":1}]"#)
            .patch("/api/v1/issues/1", r#"{"number":1,"state":"open"}"#)
            .route("GET", "/api/v1/missing", 404, r#"{"message":"nope"}"#)
            .default_body(r#"{"fallthrough":true}"#)
            .start();

        // A query string is matched away: the route is on the bare path.
        let (status, body) = request(&forge, "GET", "/api/v1/issues?state=open&page=2", &[], "");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(body, r#"[{"number":1}]"#);

        // A unicode body survives the length-delimited read verbatim, and the
        // headers a real client stamps alongside it are kept.
        let (status, body) = request(
            &forge,
            "PATCH",
            "/api/v1/issues/1",
            &[
                "Authorization: token SECRET-PAT-9f3a",
                "Content-Type: application/json",
            ],
            unicode,
        );
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(body, r#"{"number":1,"state":"open"}"#);

        // A non-200 route carries its status through.
        let (status, body) = request(&forge, "GET", "/api/v1/missing", &[], "");
        assert_eq!(status, "HTTP/1.1 404 Error");
        assert_eq!(body, r#"{"message":"nope"}"#);

        // Anything unrouted — including an unrouted *method* on a routed path —
        // falls through to the default body with a 200.
        let (status, body) = request(&forge, "DELETE", "/api/v1/issues", &[], "");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(body, r#"{"fallthrough":true}"#);

        let seen = forge.captured();
        assert_eq!(
            seen.iter()
                .map(|c| (c.method.as_str(), c.target.as_str(), c.path()))
                .collect::<Vec<_>>(),
            vec![
                ("GET", "/api/v1/issues?state=open&page=2", "/api/v1/issues"),
                ("PATCH", "/api/v1/issues/1", "/api/v1/issues/1"),
                ("GET", "/api/v1/missing", "/api/v1/missing"),
                ("DELETE", "/api/v1/issues", "/api/v1/issues"),
            ],
            "every request is captured with its query string intact and its path split off",
        );
        assert_eq!(seen[1].body, unicode, "the unicode body round-trips");
        assert_eq!(seen[0].body, "", "a bodiless GET captures an empty body");

        // Headers are captured verbatim and looked up case-insensitively, with the
        // value's own case (a token's case matters) preserved.
        assert_eq!(
            seen[1].header("AUTHORIZATION").as_deref(),
            Some("token SECRET-PAT-9f3a")
        );
        assert_eq!(
            seen[1].header("content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(
            seen[1].header("x-absent"),
            None,
            "a header the request never sent reads as absent"
        );
        assert_eq!(
            seen[0].header("authorization"),
            None,
            "headers are per-request, not pooled across the capture log"
        );
        // The raw header lines are kept verbatim, in arrival order.
        assert_eq!(seen[0].headers, vec!["Host: x", "Content-Length: 0"]);

        // The two query helpers the vendor suites assert through.
        assert!(forge.saw("GET", "/issues"), "substring match on the path");
        assert!(
            forge.saw_body("PATCH", "/issues/1", "修复"),
            "body match survives multi-byte glyphs"
        );
        assert!(
            !forge.saw_body("PATCH", "/issues/1", "unrelated"),
            "a body that does not contain the needle is not a match"
        );
        assert!(!forge.saw("PUT", "/issues"), "the method must match too");
    }
}
