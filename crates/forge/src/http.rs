//! The vendor-blind HTTP request/response spine the forge clients share: one
//! **process-wide pooled agent**, absolute-URL construction off an already-resolved
//! API root, credential stamping, the send-and-decode path, the JSON extraction
//! helpers, and the status/transport/decode error mapping.
//!
//! The agent is shared rather than per-client ([`agent_for`]): ureq keys its
//! connection pool on `scheme|hostname|port|proxy` and each request stamps its own
//! credential, so a whole daemon's services — a dozen Trello triggers against one
//! host — ride a handful of warm sockets instead of dialling out once per request.
//! ureq expires an idle socket itself ([`AGENT_MAX_IDLE`] is handed to its pool as
//! `max_idle_age`), so what the spine's own generation table adds is
//! [`AGENT_MAX_AGE`]: the bound on a *busy* agent, which no idle expiry ever
//! reaches, past which the whole pool is retired rather than kept warm forever.
//!
//! What the spine deliberately does *not* own is as load-bearing as what it does.
//! It never resolves a host, never appends an API-version prefix and never trims a
//! configured base — the caller hands it a **finished** API root, so no
//! normalization semantics change hands. It names no endpoint either:
//! [`HttpClient::request`] hands the [`ForgeRequest`] back so the caller adds its
//! own `.query(…)` pairs in plain sight, which is what keeps the built URL visible
//! on the wire to a loopback responder rather than hidden behind an abstraction.
//! And the failure vocabulary is the caller's: it implements [`HttpError`] on its
//! own error type, so the spine constructs errors it cannot name.
//!
//! The credential ([`Auth`]) is the one thing the spine *does* stamp for the
//! caller, and it stamps it in exactly one place ([`HttpClient::request`]) — so a
//! vendor whose credential rides the **URL** (`?key=…&token=…`) never names it at
//! an endpoint. That shape is why [`transport_reason`] never renders a
//! `ureq::Error` blindly: two of ureq's variants embed the failed request's URI in
//! their `Display`, which for a query credential *is* the secret, so those two are
//! named and answered with a fixed string. Keeping the reason URL-free is a rule
//! the spine enforces once for every caller rather than one each caller has to
//! remember.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use afkd_engine::log::{LogSink, LogStream};
use serde_json::Value;

use crate::lock;

/// How long a forge call waits to establish a connection before giving up. A
/// wedged socket must not park a unit thread forever (it would never reach the
/// in-flight slot release), so even the "healthy" budget is finite.
///
/// ureq splits the budget across the resolved addresses on a halving weight, so the
/// first address keeps the largest share — the whole 5s against one address, 3.3s
/// against two — against the ~0.04s a healthy connect costs, while a poll that lands
/// on a black-holed CDN edge degrades to a fast transport error instead of a long
/// silent wait, and the next poll re-resolves.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a forge call waits for the response (read/write) before giving up. A
/// stalled response degrades to a transport error the trigger's wind-down already
/// releases the slot past.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Past this, a forge call is narrated to the caller's log sink (when one is
/// installed via [`HttpClient::with_slow_log`]) — the visibility half of the
/// stalled-poll story: a board that answers in twelve seconds says so, instead of
/// the service sitting on `Checking` with nothing to read.
pub const SLOW_CALL_THRESHOLD: Duration = Duration::from_secs(3);

/// Idle longer than this and the pooled sockets are assumed stale: the peer, a NAT
/// or the tunnel exit may have dropped them without ever sending a FIN.
///
/// Handed to ureq as its pool's `max_idle_age` ([`build_agent`]) *and* read by the
/// recycle rule below, so a socket ureq would still offer is never one this spine
/// disagrees about.
const AGENT_MAX_IDLE: Duration = Duration::from_secs(60);

/// And never hand out one generation's sockets longer than this, however busy it
/// is — the bound that actually bites on a daemon whose services keep the agent
/// warm, where [`AGENT_MAX_IDLE`] never fires.
const AGENT_MAX_AGE: Duration = Duration::from_secs(300);

/// One generation of the shared agent: the agent itself plus the two instants the
/// recycle rule reads.
struct Generation {
    agent: ureq::Agent,
    created: Instant,
    last_used: Instant,
}

impl Generation {
    /// A fresh generation built for the `connect`/`read` budgets, born at `now`.
    fn new(connect: Duration, read: Duration, now: Instant) -> Self {
        Self {
            agent: build_agent(connect, read),
            created: now,
            last_used: now,
        }
    }
}

/// The process-wide agent registry, keyed by the timeout pair a client was built
/// with. Every production client passes the two defaults, so a daemon gets **one**
/// agent (and one pool) across every service and vendor, while a test client on
/// short timeouts gets its own.
static AGENTS: OnceLock<Mutex<HashMap<(Duration, Duration), Generation>>> = OnceLock::new();

/// Whether a generation must be rebuilt: idle past [`AGENT_MAX_IDLE`], or alive
/// past [`AGENT_MAX_AGE`] however busy it has been.
///
/// The idle half is belt-and-braces now that ureq's pool carries the same bound as
/// `max_idle_age`; the age half is the one with no ureq equivalent, and the one
/// that actually bites on a daemon whose services keep the agent warm.
///
/// A pure function of three instants, so the policy is testable without a clock.
fn agent_expired(created: Instant, last_used: Instant, now: Instant) -> bool {
    now.duration_since(last_used) > AGENT_MAX_IDLE || now.duration_since(created) > AGENT_MAX_AGE
}

/// The shared agent for the `connect`/`read` budgets, rebuilt past either expiry
/// bound and stamped as used.
///
/// Asked **per request**, never held from construction: a clone retained by a
/// dozen long-lived clients would keep the retired generation — and its pool —
/// alive forever, and the expiry above would never take effect. The critical
/// section is a hash lookup, two instant compares and an `Arc` clone; it is never
/// held across I/O.
fn agent_for(connect: Duration, read: Duration) -> ureq::Agent {
    let mut table = lock(AGENTS.get_or_init(Default::default));
    let now = Instant::now();
    let generation = table
        .entry((connect, read))
        .or_insert_with(|| Generation::new(connect, read, now));
    if agent_expired(generation.created, generation.last_used, now) {
        *generation = Generation::new(connect, read, now);
    }
    generation.last_used = now;
    generation.agent.clone()
}

/// Build one pooled, timeout-configured agent.
///
/// `timeout_global` is what makes pooling safe: it is the only budget measured from
/// the request's *start*, so a recycled connection to a peer that accepted and then
/// went silent trips at `connect + read` instead of parking the thread forever. It
/// never shortens a connect — ureq applies the explicit `timeout_connect` to the
/// dial and the global deadline to the whole call.
///
/// The four per-op budgets under it bound each leg of the exchange separately, and
/// `timeout_send_request` is the one that closes the last hole: the request prelude
/// written to a recycled socket, which no earlier timeout covered, so a peer that
/// accepted, advertised a zero window and never drained could park the thread on a
/// sub-KB write.
fn build_agent(connect: Duration, read: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(connect))
        .timeout_send_request(Some(read))
        .timeout_send_body(Some(read))
        .timeout_recv_response(Some(read))
        .timeout_recv_body(Some(read))
        .timeout_global(Some(connect + read))
        // ureq pools 10 idle sockets overall and 3 per host. Both are raised: a
        // daemon's services span several vendors and hosts, and a few triggers
        // polling one board at once each want a warm socket. The numbers are the
        // pool the tree has always run, pinned rather than inherited, so a change
        // to ureq's defaults cannot resize it silently.
        .max_idle_connections(100)
        .max_idle_connections_per_host(4)
        // ureq's own idle expiry, defaulted to 15s, widened onto the spine's bound
        // so ureq's pool and the generation table above agree on one number.
        .max_idle_age(AGENT_MAX_IDLE)
        .build()
        .new_agent()
}

/// A caller's log sink plus the elapsed a call must exceed to reach it.
struct SlowLog {
    sink: Arc<dyn LogSink>,
    threshold: Duration,
}

/// The credential stamped on every request, in whichever of the two shapes the
/// vendor's API takes. The caller names the pair(s), so the spine stamps a
/// credential it cannot name.
///
/// A [`Query`](Self::Query) credential rides the **URL**, which is what makes
/// [`transport_reason`]'s URL-free rule load-bearing rather than merely tidy: the
/// two `ureq::Error` variants that render the request URI would fold a live key and
/// token into whatever the caller logs.
pub enum Auth {
    /// A header **name** and the full header **value**, e.g. a scheme-prefixed
    /// `Authorization` value or a vendor's own header name carrying a bare token.
    Header {
        /// The header name to set.
        name: String,
        /// The header value to set, verbatim.
        value: String,
    },
    /// Query parameters folded onto every request's URL, in order, e.g. Trello's
    /// `?key=…&token=…`.
    Query(Vec<(String, String)>),
}

impl Auth {
    /// A [`Header`](Self::Header) credential from a `name` / `value` pair.
    pub fn header(name: impl Into<String>, value: impl Into<String>) -> Self {
        Auth::Header {
            name: name.into(),
            value: value.into(),
        }
    }

    /// A [`Query`](Self::Query) credential from the `key=value` pairs to append.
    pub fn query(pairs: Vec<(String, String)>) -> Self {
        Auth::Query(pairs)
    }
}

/// A request [`HttpClient::request`] built and handed back unexecuted, over
/// whichever of ureq's two builder typestates the verb takes.
///
/// ureq has no dynamic `request(method, url)`: each verb is its own method, and the
/// ones that carry a body hand back a different type from the ones that do not.
/// Wrapping both keeps the spine's seam a single `request(method, path)` the vendor
/// clients chain `.query(…)` onto without naming a verb's type — which is what lets
/// one vendor-blind call site serve GET, POST, PUT, DELETE and PATCH alike.
pub enum ForgeRequest {
    /// A verb ureq builds without a request body: GET, DELETE.
    NoBody(ureq::RequestBuilder<ureq::typestate::WithoutBody>),
    /// A verb ureq builds with one: POST, PUT, PATCH.
    WithBody(ureq::RequestBuilder<ureq::typestate::WithBody>),
}

impl ForgeRequest {
    /// Append one `key=value` query pair, percent-encoded onto the request target.
    ///
    /// Appends rather than replaces, so a caller may repeat a key — and so the
    /// credential's pairs, stamped first, always lead.
    pub fn query(self, key: &str, value: &str) -> Self {
        match self {
            ForgeRequest::NoBody(r) => ForgeRequest::NoBody(r.query(key, value)),
            ForgeRequest::WithBody(r) => ForgeRequest::WithBody(r.query(key, value)),
        }
    }

    /// Set one header, verbatim — the [`Auth::Header`] stamp and `send_json`'s
    /// content type.
    pub fn header(self, name: &str, value: &str) -> Self {
        match self {
            ForgeRequest::NoBody(r) => ForgeRequest::NoBody(r.header(name, value)),
            ForgeRequest::WithBody(r) => ForgeRequest::WithBody(r.header(name, value)),
        }
    }

    /// Send the request with no body, whichever typestate it holds.
    fn call(self) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        match self {
            ForgeRequest::NoBody(r) => r.call(),
            ForgeRequest::WithBody(r) => r.send_empty(),
        }
    }

    /// Send the request carrying `body`.
    ///
    /// A bodyless verb is forced to send one rather than refused: the seam has to
    /// be total, and a caller that hands a body to a GET means it. No caller in the
    /// tree reaches that arm — every `send_json` site is a POST, PUT or PATCH.
    fn send_body(self, body: &str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        match self {
            ForgeRequest::NoBody(r) => r.force_send_body().send(body),
            ForgeRequest::WithBody(r) => r.send(body),
        }
    }

    /// Send the request with no body, with the status-to-error translation turned
    /// **off** for this one request — so a 4xx/5xx arrives as an `Ok` response whose
    /// body is still readable.
    ///
    /// `config()` here is request-scoped (`build()` hands the builder back, not an
    /// agent), so the process-wide agent's configuration is untouched.
    fn call_reading_any_status(self) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        match self {
            ForgeRequest::NoBody(r) => r.config().http_status_as_error(false).build().call(),
            ForgeRequest::WithBody(r) => {
                r.config().http_status_as_error(false).build().send_empty()
            }
        }
    }
}

/// The failure vocabulary a caller's error type supplies so the spine can report a
/// fault without naming one: three constructors tagged with the **stage** of work
/// the call belonged to, plus the JSON extraction helpers built on them.
///
/// Implementing this on an existing error enum is what keeps every downstream
/// signature — and every rendered message — untouched by the lift.
pub trait HttpError: Sized {
    /// The forge answered with a non-success HTTP status.
    fn status(stage: &'static str, status: u16) -> Self;

    /// The request never produced a response (connection/transport failure).
    /// `reason` is built URL-free, so no credential rides it.
    fn transport(stage: &'static str, reason: String) -> Self;

    /// The response body could not be decoded into the expected shape.
    fn decode(stage: &'static str, reason: &str) -> Self;

    /// Parse a response body as JSON, mapping a syntax error onto [`decode`](Self::decode).
    fn decode_json(stage: &'static str, body: &str) -> Result<Value, Self> {
        serde_json::from_str(body).map_err(|e| Self::decode(stage, &e.to_string()))
    }

    /// Read `value` as a JSON array, or fail with a [`decode`](Self::decode) error
    /// naming `what` was expected (e.g. `issues`).
    fn as_array<'a>(
        stage: &'static str,
        value: &'a Value,
        what: &str,
    ) -> Result<&'a Vec<Value>, Self> {
        value
            .as_array()
            .ok_or_else(|| Self::decode(stage, &format!("expected an array of {what}")))
    }
}

/// A timeout-configured HTTP client bound to one API root, one credential, and one
/// caller error type `E`.
///
/// `PhantomData<fn() -> E>` (rather than `PhantomData<E>`) keeps the client
/// `Send + Sync` unconditionally — each caller shares one client across its poll
/// loop and the background unit threads it launches. The [`LogSink`] behind the
/// optional slow-call narration is `Send + Sync` for the same reason.
pub struct HttpClient<E> {
    base: String,
    auth: Auth,
    /// The connect/read budgets this client's requests ride, and the key its
    /// agent generation is registered under. The agent itself is **not** held:
    /// [`agent_for`] is asked per request, so a generation can actually retire.
    connect: Duration,
    read: Duration,
    /// Where a call that drags past its threshold is narrated, when the caller
    /// installed a sink ([`with_slow_log`](Self::with_slow_log)).
    slow_log: Option<SlowLog>,
    _err: PhantomData<fn() -> E>,
}

impl<E: HttpError> HttpClient<E> {
    /// A client against an **already-resolved** API root `base` (nothing here trims
    /// or suffixes it), stamping `auth` on every request, with explicit
    /// connect/read timeouts. The `read` budget bounds the write side too.
    ///
    /// The timeouts also key the shared agent ([`agent_for`]), so two clients built
    /// with the same pair pool their connections together.
    pub fn new(base: impl Into<String>, auth: Auth, connect: Duration, read: Duration) -> Self {
        Self {
            base: base.into(),
            auth,
            connect,
            read,
            slow_log: None,
            _err: PhantomData,
        }
    }

    /// Narrate every call that takes longer than `threshold` to `sink`, on
    /// [`LogStream::Stdout`]. Consuming, so it chains onto the constructor at the
    /// wiring site. Without it (the default) a slow call says nothing.
    pub fn with_slow_log(mut self, sink: Arc<dyn LogSink>, threshold: Duration) -> Self {
        self.slow_log = Some(SlowLog { sink, threshold });
        self
    }

    /// The API root every request is built off, as the caller handed it over.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Write one line naming `stage` and `elapsed` when the call dragged past the
    /// installed threshold.
    ///
    /// Deliberately [`LogStream::Stdout`] and never a fault signal: a slow board is
    /// not an error, and narrating it as one would mark the service's dashboard card
    /// non-idle — the same line the drive's `Diagnostics` draws between `narrate`
    /// and `diagnose`.
    fn note_slow(&self, stage: &'static str, elapsed: Duration) {
        let Some(slow) = &self.slow_log else {
            return;
        };
        if elapsed < slow.threshold {
            return;
        }
        let line = format!(
            "afkd: slow forge call: {stage} took {:.1}s\n",
            elapsed.as_secs_f64()
        );
        slow.sink.write_line(LogStream::Stdout, line.as_bytes());
    }

    /// A `method` request for the base-relative `path`, with the credential already
    /// stamped — as a header, or as the leading query pairs. Handed back unexecuted
    /// so the caller appends its own `.query(k, v)` pairs (after the credential's)
    /// before passing it to [`send`](Self::send) or [`send_json`](Self::send_json).
    pub fn request(&self, method: &str, path: &str) -> ForgeRequest {
        let agent = agent_for(self.connect, self.read);
        let url = format!("{}{path}", self.base);
        let req = match method {
            "POST" => ForgeRequest::WithBody(agent.post(&url)),
            "PUT" => ForgeRequest::WithBody(agent.put(&url)),
            "PATCH" => ForgeRequest::WithBody(agent.patch(&url)),
            "DELETE" => ForgeRequest::NoBody(agent.delete(&url)),
            // GET, and — deliberately, rather than by panic — any verb outside the
            // five in use. The vocabulary is a literal at every call site, so a
            // vendor cannot reach this arm at runtime, and a library seam driven
            // from a trigger thread is the wrong place to abort a daemon.
            _ => ForgeRequest::NoBody(agent.get(&url)),
        };
        match &self.auth {
            Auth::Header { name, value } => req.header(name, value),
            Auth::Query(pairs) => pairs.iter().fold(req, |req, (k, v)| req.query(k, v)),
        }
    }

    /// GET `path` with the credential, returning the body text.
    pub fn get(&self, stage: &'static str, path: &str) -> Result<String, E> {
        self.send(stage, self.request("GET", path))
    }

    /// Execute a built request, mapping ureq's outcome onto an `E` and reading the
    /// body text. Kept generic over the verb so each endpoint reads as one call.
    ///
    /// The timing brackets the body read as well as the round trip, so a reply that
    /// arrives promptly and then drains slowly still narrates as slow.
    pub fn send(&self, stage: &'static str, req: ForgeRequest) -> Result<String, E> {
        let started = Instant::now();
        let out = map_outcome(stage, req.call());
        self.note_slow(stage, started.elapsed());
        out
    }

    /// Send a JSON `payload` as the request body with the right content type,
    /// mapping the outcome onto an `E` and reading the body text. We serialize via
    /// `serde_json` and hand ureq the finished string rather than using its own
    /// `send_json` (which needs ureq's `json` feature), keeping the dep set minimal.
    pub fn send_json(
        &self,
        stage: &'static str,
        req: ForgeRequest,
        payload: &Value,
    ) -> Result<String, E> {
        let started = Instant::now();
        let result = req
            .header("Content-Type", "application/json")
            .send_body(&payload.to_string());
        let out = map_outcome(stage, result);
        self.note_slow(stage, started.elapsed());
        out
    }

    /// Execute a built request, letting the caller **judge** a non-success status
    /// off its body before it becomes an error: when `tolerate(status, body)` holds,
    /// the body is returned as `Ok` instead.
    ///
    /// The vendor-blind shape of "this forge faults an idempotent re-do rather than
    /// no-op-ing it". The spine cannot recognize such a fault — the status is
    /// generic and the wording is the vendor's — so the predicate is the caller's,
    /// while the body-reading and the error mapping stay here. Every other outcome
    /// (success, transport failure, a status the predicate rejects) goes through
    /// the same mapping [`send`](Self::send) does.
    pub fn send_tolerating(
        &self,
        stage: &'static str,
        req: ForgeRequest,
        tolerate: impl Fn(u16, &str) -> bool,
    ) -> Result<String, E> {
        let started = Instant::now();
        // With the status translation off, a 4xx/5xx arrives as `Ok` with its body
        // intact — the one thing this path needs and `map_outcome` throws away —
        // and every `Err` left is a transport failure, which the predicate must
        // never see because there is no status to judge.
        let out = match req.call_reading_any_status() {
            Err(e) => Err(E::transport(stage, transport_reason(&e))),
            Ok(mut resp) => {
                let status = resp.status();
                if !(status.is_client_error() || status.is_server_error()) {
                    // Not a fault by ureq's own reckoning — the boundary it draws
                    // when it translates a status to an error — so it is read
                    // exactly as `send` reads it, decode failure and all.
                    read_body(stage, &mut resp)
                } else {
                    // An unreadable body is an empty one: a fault the predicate
                    // cannot recognize, so it stays an error.
                    let body = resp.body_mut().read_to_string().unwrap_or_default();
                    let status = status.as_u16();
                    if tolerate(status, &body) {
                        Ok(body)
                    } else {
                        Err(E::status(stage, status))
                    }
                }
            }
        };
        self.note_slow(stage, started.elapsed());
        out
    }
}

/// Map ureq's request outcome onto the caller's error vocabulary, reading a
/// successful response to text.
fn map_outcome<E: HttpError>(
    stage: &'static str,
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<String, E> {
    match result {
        Ok(mut resp) => read_body(stage, &mut resp),
        Err(ureq::Error::StatusCode(status)) => Err(E::status(stage, status)),
        // Everything else ureq can raise — `Io`, `Timeout`, `HostNotFound`,
        // `ConnectionFailed`, `Protocol`, `Tls`, a malformed URI — is a request
        // that produced no response. `ureq::Error` is `#[non_exhaustive]`, so this
        // arm is required as well as correct.
        Err(other) => Err(E::transport(stage, transport_reason(&other))),
    }
}

/// Read an arrived response to text: a premature EOF mid-body is a **decode**
/// failure, not a transport one — the status line already arrived.
fn read_body<E: HttpError>(
    stage: &'static str,
    resp: &mut ureq::http::Response<ureq::Body>,
) -> Result<String, E> {
    resp.body_mut()
        .read_to_string()
        .map_err(|e| E::decode(stage, &transport_reason(&e)))
}

/// A failure's reason, built **without** the request URL.
///
/// Two of ureq's error variants render the request URI in their `Display`:
/// `BadUri`, built from the URI it rejected, and `RequireHttpsOnly`, built from the
/// URI *after* the query pairs are merged onto it. Either would fold an
/// [`Auth::Query`] credential — a live key and token — into an error the caller
/// logs, so both are named here and answered with a fixed string rather than
/// rendered. Every other variant's `Display` is URL-free and passes through with
/// its diagnostic intact ("io: Connection refused", "timeout: global").
///
/// The rule is a boundary, not a reproduction of a leak: the spine never enables
/// `https_only`, and ureq validates a URI before merging the query onto it, so
/// neither arm is reachable end to end carrying a credential. What keeps it honest
/// against a future variant that starts rendering a URI is the unit test that feeds
/// both variants a credential-bearing URI directly.
fn transport_reason(e: &ureq::Error) -> String {
    match e {
        ureq::Error::BadUri(_) => "bad uri".to_string(),
        ureq::Error::RequireHttpsOnly(_) => "https required".to_string(),
        other => other.to_string(),
    }
}

/// Percent-encode a string for use as a single URL path segment, escaping every
/// byte outside the unreserved set (`A–Z a–z 0–9 - _ . ~`) — so a name carrying a
/// `/` becomes one segment rather than two.
pub fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    //! The spine driven over a real loopback socket (`testutil::Forge`), against a
    //! caller error type forge cannot name — which also proves [`HttpError`] is
    //! implementable from outside this crate.

    use super::*;
    use crate::testutil::Forge;
    use afkd_engine::testutil::RecordingSink;
    use std::fmt;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// A stand-in for a caller's error enum: the same three staged variants every
    /// forge client carries, with a `Display` to assert a secret never reaches it.
    #[derive(Debug, PartialEq, Eq)]
    enum TestError {
        Status { stage: &'static str, status: u16 },
        Transport { stage: &'static str, reason: String },
        Decode { stage: &'static str, reason: String },
    }

    impl HttpError for TestError {
        fn status(stage: &'static str, status: u16) -> Self {
            TestError::Status { stage, status }
        }
        fn transport(stage: &'static str, reason: String) -> Self {
            TestError::Transport { stage, reason }
        }
        fn decode(stage: &'static str, reason: &str) -> Self {
            TestError::Decode {
                stage,
                reason: reason.to_string(),
            }
        }
    }

    impl fmt::Display for TestError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                TestError::Status { stage, status } => write!(f, "{stage}: status {status}"),
                TestError::Transport { stage, reason } => {
                    write!(f, "{stage}: no response ({reason})")
                }
                TestError::Decode { stage, reason } => {
                    write!(f, "{stage}: undecodable response ({reason})")
                }
            }
        }
    }

    fn client(base: &str, auth: Auth) -> HttpClient<TestError> {
        HttpClient::new(base, auth, DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT)
    }

    /// The landmine test: the spine hands the request builder back, so the query
    /// the caller appends still rides the request *line* — the loopback routes on
    /// the bare path while the query stays assertable off the captured target —
    /// and the credential lands as a header, not in the URL.
    ///
    /// Driven with both auth *shapes* the vendors use (a scheme-prefixed
    /// `Authorization` value and a custom header name carrying a bare token) and
    /// with query values that break naive encoders: a `/`, spaces, and multi-byte
    /// text (CJK, an em dash, an accented Latin letter).
    #[test]
    fn a_request_carries_its_auth_header_and_keeps_its_query_on_the_wire() {
        let forge = Forge::builder()
            .get("/repos/acme/widgets/issues", "[]")
            .start();

        let scheme_auth = client(
            forge.base_url(),
            Auth::header("Authorization", "token SECRET-PAT-9f3a"),
        );
        let req = scheme_auth
            .request("GET", "/repos/acme/widgets/issues")
            .query("labels", "afkd/ready")
            .query("q", "修复 — naïve");
        assert_eq!(scheme_auth.send("list issues", req).unwrap(), "[]");

        let custom_auth = client(
            forge.base_url(),
            Auth::header("PRIVATE-TOKEN", "SECRET-PAT-9f3a"),
        );
        assert_eq!(custom_auth.get("current user", "/user").unwrap(), "[]");

        let seen = forge.captured();
        assert_eq!(seen.len(), 2);

        // The query is percent-encoded onto the request target: the `/` becomes
        // `%2F`, the spaces `%20`, and the multi-byte text its UTF-8 bytes — none
        // of it reaching the routed path, which stays bare.
        assert_eq!(
            seen[0].target,
            "/repos/acme/widgets/issues?labels=afkd%2Fready\
             &q=%E4%BF%AE%E5%A4%8D%20%E2%80%94%20na%C3%AFve",
            "the appended query rides the request line verbatim"
        );
        assert_eq!(
            seen[0].path(),
            "/repos/acme/widgets/issues",
            "the loopback still routes on the bare path"
        );
        assert_eq!(
            seen[0].header("authorization").as_deref(),
            Some("token SECRET-PAT-9f3a"),
            "the caller's scheme-prefixed value is stamped verbatim"
        );

        // The second shape: a header the spine cannot name, with no query at all.
        assert_eq!(seen[1].target, "/user");
        assert_eq!(
            seen[1].header("private-token").as_deref(),
            Some("SECRET-PAT-9f3a")
        );
        assert_eq!(
            seen[1].header("authorization"),
            None,
            "only the caller's own header is set"
        );
        // Neither request smuggles the secret into the URL.
        assert!(
            seen.iter().all(|c| !c.target.contains("SECRET")),
            "auth rides a header, never the target: {seen:?}"
        );
    }

    /// A JSON write: the content type is stamped and the payload reaches the wire
    /// byte-exact. The payload is the shape a real comment body is — multi-line,
    /// unicode, and carrying an embedded quote — so the serialization is proven on
    /// something an escaping bug would mangle.
    #[test]
    fn send_json_stamps_the_content_type_and_sends_the_payload_verbatim() {
        let forge = Forge::builder()
            .post("/repos/acme/widgets/issues/5/comments", "{}")
            .start();
        let c = client(forge.base_url(), Auth::header("Authorization", "Bearer t"));

        let text = "第一行 — naïve ✨\n\nthe \"quoted\" claim in §2 is wrong\n";
        let payload = serde_json::json!({ "body": text });
        let req = c.request("POST", "/repos/acme/widgets/issues/5/comments");
        assert_eq!(c.send_json("post comment", req, &payload).unwrap(), "{}");

        let seen = forge.captured();
        assert_eq!(seen[0].method, "POST");
        assert_eq!(
            seen[0].header("content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(
            seen[0].body,
            payload.to_string(),
            "the payload is sent verbatim, newlines and multi-byte glyphs escaped by serde_json"
        );
        // The round trip is what a forge would do with it: the body decodes back
        // to the exact text, interior newlines and all.
        let back = TestError::decode_json("post comment", &seen[0].body).unwrap();
        assert_eq!(back["body"], text);
    }

    /// A routed non-success status becomes a staged status error, with the stage
    /// tag the caller passed intact.
    #[test]
    fn a_non_success_status_maps_to_a_staged_status_error() {
        let forge = Forge::builder()
            .route(
                "GET",
                "/repos/acme/widgets/issues/9",
                404,
                r#"{"message":"nope"}"#,
            )
            .start();
        let c = client(forge.base_url(), Auth::header("Authorization", "Bearer t"));
        let err = c
            .get("get issue", "/repos/acme/widgets/issues/9")
            .unwrap_err();
        assert_eq!(
            err,
            TestError::Status {
                stage: "get issue",
                status: 404
            }
        );
        // The stage tag is what the caller renders, so the message names it.
        assert_eq!(err.to_string(), "get issue: status 404");
    }

    /// The security invariant of the lifted code: a connection that never lands
    /// becomes a staged transport error whose reason — and rendered message — is
    /// built URL-free, so the credential appears in neither.
    #[test]
    fn a_transport_failure_maps_to_a_staged_transport_error_without_the_secret() {
        // An ephemeral port bound and immediately released: nothing is listening.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let token = "SUPERSECRET-PAT-9f3a";
        let c = client(
            &format!("http://127.0.0.1:{port}"),
            Auth::header("Authorization", format!("token {token}")),
        );
        let err = c.get("current user", "/user").unwrap_err();
        let TestError::Transport { stage, reason } = &err else {
            panic!("expected a transport error, got {err:?}");
        };
        assert_eq!(*stage, "current user");
        assert!(
            !reason.contains(token),
            "token leaked into reason: {reason}"
        );
        assert!(
            !err.to_string().contains(token),
            "token leaked into Display: {err}"
        );
    }

    /// The same invariant for the credential shape that actually rides the URL —
    /// and the reason the rule is load-bearing rather than tidy. In two halves over
    /// one `Auth::query` credential:
    ///
    /// 1. against a live loopback, the captured target **does** carry `key=…` and
    ///    `token=…` — so the `Query` arm is proven to stamp on the wire and the
    ///    second half is not vacuous;
    /// 2. against a dead port, neither the transport reason nor its `Display`
    ///    carries either secret, though the URL that failed held both.
    #[test]
    fn a_query_auth_transport_failure_leaks_neither_key_nor_token() {
        let key = "SUPERSECRET-KEY-1b2c";
        let token = "SUPERSECRET-TOKEN-9f3a";
        let auth = || {
            Auth::query(vec![
                ("key".to_string(), key.to_string()),
                ("token".to_string(), token.to_string()),
            ])
        };

        // Half 1: the credential really is in the URL.
        let forge = Forge::builder().get("/members/me", "{}").start();
        let c = client(forge.base_url(), auth());
        assert_eq!(c.get("current user", "/members/me").unwrap(), "{}");
        let seen = forge.captured();
        assert_eq!(
            seen[0].target,
            format!("/members/me?key={key}&token={token}"),
            "the query credential is stamped on the request line"
        );
        assert_eq!(
            seen[0].header("authorization"),
            None,
            "a query credential sets no header"
        );

        // Half 2: and the failure that URL produces carries neither half of it.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let c = client(&format!("http://127.0.0.1:{port}"), auth());
        let err = c.get("current user", "/members/me").unwrap_err();
        let TestError::Transport { stage, reason } = &err else {
            panic!("expected a transport error, got {err:?}");
        };
        assert_eq!(*stage, "current user");
        assert!(
            !reason.contains(key) && !reason.contains(token),
            "the auth query leaked into reason: {reason}"
        );
        let shown = err.to_string();
        assert!(
            !shown.contains(key) && !shown.contains(token),
            "the auth query leaked into Display: {shown}"
        );
    }

    /// The URL-free rule at the boundary it actually guards: the two `ureq::Error`
    /// variants whose `Display` renders the request URI, fed the merged,
    /// credential-bearing URI they would carry, answer with a fixed string.
    ///
    /// This is the guard with teeth. Neither variant is reachable end to end
    /// carrying a credential — ureq validates a URI *before* merging the query onto
    /// it, and the spine never enables `https_only` — so what would catch a future
    /// variant that starts rendering a URI is feeding the variants directly. The
    /// control makes it non-vacuous in the test rather than by inspection: ureq's
    /// own rendering of the same fixture *does* carry the key. And a URL-free
    /// variant still passes its diagnostic through, so the rule is a named pair
    /// rather than a blanket blanking.
    #[test]
    fn transport_reason_drops_the_uri_from_the_two_variants_that_render_it() {
        let key = "SUPERSECRET-KEY-1b2c";
        let token = "SUPERSECRET-TOKEN-9f3a";
        let uri = format!("http://board.example/1/members/me?key={key}&token={token}");

        for (err, expected) in [
            (ureq::Error::BadUri(uri.clone()), "bad uri"),
            (ureq::Error::RequireHttpsOnly(uri.clone()), "https required"),
        ] {
            let rendered = err.to_string();
            assert!(
                rendered.contains(key) && rendered.contains(token),
                "the fixture must be one ureq itself leaks, got {rendered}"
            );
            let reason = transport_reason(&err);
            assert_eq!(reason, expected, "from {rendered}");
            for needle in [key, token, "key=", "token="] {
                assert!(
                    !reason.contains(needle),
                    "{needle:?} survived into the reason: {reason}"
                );
            }
        }

        // A variant that renders no URI keeps its diagnostic verbatim.
        assert_eq!(
            transport_reason(&ureq::Error::HostNotFound),
            "host not found"
        );
    }

    /// The end-to-end half of the same rule: a malformed API root faults as a
    /// **staged transport error** — not a panic, not a status — and carries neither
    /// half of the query credential that was stamped on it.
    ///
    /// Driven over both shapes "an API root with no scheme" takes, because ureq
    /// splits them: `//host/api` parses as a URI with an authority and no scheme
    /// (`Error::BadUri`), while `host/api` is not a URI at all and faults in the
    /// `http` crate's builder (`Error::Http`). Both must degrade the same way.
    ///
    /// This half is a boundary guard, not a leak reproduction: the `BadUri` is
    /// raised before the credential's pairs are merged onto the URI, so it could
    /// not leak them even unguarded — see
    /// [`transport_reason_drops_the_uri_from_the_two_variants_that_render_it`] for
    /// the assertion that has teeth.
    #[test]
    fn a_scheme_less_api_root_faults_without_the_query_credential() {
        let key = "SUPERSECRET-KEY-1b2c";
        let token = "SUPERSECRET-TOKEN-9f3a";
        for base in ["//127.0.0.1:9/api", "127.0.0.1:9/api"] {
            let c = client(
                base,
                Auth::query(vec![
                    ("key".to_string(), key.to_string()),
                    ("token".to_string(), token.to_string()),
                ]),
            );
            let err = c.get("current user", "/members/me").unwrap_err();
            let TestError::Transport { stage, reason } = &err else {
                panic!("expected a transport error from {base:?}, got {err:?}");
            };
            assert_eq!(*stage, "current user");
            let shown = err.to_string();
            for needle in [key, token, "key=", "token="] {
                assert!(
                    !reason.contains(needle),
                    "{needle:?} leaked into the reason from {base:?}: {reason}"
                );
                assert!(
                    !shown.contains(needle),
                    "{needle:?} leaked into the Display from {base:?}: {shown}"
                );
            }
        }
    }

    /// The pool the spine runs is **pinned**, not inherited: ureq defaults to 10
    /// idle sockets overall, 3 per host and a 15s idle expiry, and [`build_agent`]
    /// overrides all three. A change to those defaults must not resize a daemon's
    /// pool — or shorten its idle bound below the generation table's — silently.
    #[test]
    fn build_agent_pins_the_pool_sizes_and_the_idle_expiry() {
        let agent = build_agent(DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT);
        let config = agent.config();
        assert_eq!(config.max_idle_connections(), 100);
        assert_eq!(config.max_idle_connections_per_host(), 4);
        assert_eq!(config.max_idle_age(), AGENT_MAX_IDLE);
    }

    /// The credential pairs and the caller's own pairs coexist on one request line,
    /// each percent-encoded, with the credential leading. Driven over the values
    /// that break a naive encoder — a `/`, spaces, CJK + an em dash — on both sides
    /// of the join, so neither the credential's encoding nor the caller's is
    /// special-cased.
    #[test]
    fn a_query_auth_request_keeps_the_callers_own_query_pairs() {
        let forge = Forge::builder().get("/lists/L9/cards", "[]").start();
        let c = client(
            forge.base_url(),
            Auth::query(vec![
                ("key".to_string(), "KEY/1 b".to_string()),
                ("token".to_string(), "TOK-修复".to_string()),
            ]),
        );
        let req = c
            .request("GET", "/lists/L9/cards")
            .query("checklists", "all")
            .query("q", "修复 — naïve");
        assert_eq!(c.send("list cards", req).unwrap(), "[]");

        let seen = forge.captured();
        assert_eq!(
            seen[0].target,
            "/lists/L9/cards?key=KEY%2F1%20b&token=TOK-%E4%BF%AE%E5%A4%8D\
             &checklists=all&q=%E4%BF%AE%E5%A4%8D%20%E2%80%94%20na%C3%AFve",
            "the credential leads, the caller's pairs follow, all percent-encoded"
        );
        assert_eq!(
            seen[0].path(),
            "/lists/L9/cards",
            "the loopback still routes on the bare path"
        );
    }

    /// The caller-judged status: a fault its predicate recognizes yields the body as
    /// `Ok` (an idempotent re-do the forge insists on faulting), the *same* status
    /// with a body the predicate rejects still errors, and a success is untouched.
    #[test]
    fn send_tolerating_returns_a_tolerated_status_body_and_still_faults_the_rest() {
        let benign = r#"{"message":"member is already on the card"}"#;
        let hostile = r#"{"message":"invalid value for idMember"}"#;
        let forge = Forge::builder()
            .route("POST", "/cards/benign/idMembers", 400, benign)
            .route("POST", "/cards/hostile/idMembers", 400, hostile)
            .post("/cards/fine/idMembers", "{}")
            .start();
        let c = client(forge.base_url(), Auth::header("Authorization", "Bearer t"));
        // The judgement is the caller's: it recognizes its own forge's wording.
        let tolerate =
            |status: u16, body: &str| status == 400 && body.contains("already on the card");

        assert_eq!(
            c.send_tolerating(
                "add member",
                c.request("POST", "/cards/benign/idMembers"),
                tolerate
            )
            .unwrap(),
            benign,
            "a tolerated fault hands the body back rather than erroring"
        );
        assert_eq!(
            c.send_tolerating(
                "add member",
                c.request("POST", "/cards/hostile/idMembers"),
                tolerate
            )
            .unwrap_err(),
            TestError::Status {
                stage: "add member",
                status: 400
            },
            "the same status with a body the predicate rejects still faults"
        );
        assert_eq!(
            c.send_tolerating(
                "add member",
                c.request("POST", "/cards/fine/idMembers"),
                tolerate
            )
            .unwrap(),
            "{}",
            "a success is read exactly as `send` reads it"
        );

        // A transport failure never reaches the predicate — there is no status to
        // judge — and still maps to a staged transport error.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let dead = client(
            &format!("http://127.0.0.1:{port}"),
            Auth::header("Authorization", "Bearer t"),
        );
        let err = dead
            .send_tolerating(
                "add member",
                dead.request("POST", "/cards/x/idMembers"),
                |_, _| panic!("the predicate must not see a transport failure"),
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                TestError::Transport {
                    stage: "add member",
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    /// Bind a loopback port and answer every request with a reply that promises 64
    /// body bytes but sends one, then closes the socket — the premature EOF a forge
    /// that dies mid-body produces. Accepts repeatedly, so one base serves several
    /// calls. The detached thread ends with the process.
    fn short_body_base() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                if read_target(&mut reader).is_none() {
                    continue;
                }
                let reply = "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nContent-Type: \
                     application/json\r\n\r\n{";
                let _ = stream.write_all(reply.as_bytes());
                stream.flush().ok();
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// A **success** whose body ends early reads the same through
    /// [`HttpClient::send_tolerating`] as through [`HttpClient::send`]: a staged
    /// decode error, because the status line already arrived.
    ///
    /// The parity is the point. `send_tolerating` is the one path that reads a
    /// non-success body itself — the thing `map_outcome` throws away — and it reads
    /// an unreadable one as empty on purpose, since the predicate cannot recognize
    /// a fault it never saw. Nothing stops that shrug from leaking onto the success
    /// leg and turning a half-arrived reply into `Ok("")`. Both legs go through the
    /// same `read_body`, and this asserts the two surfaces agree — one error value,
    /// not two hand-written expectations — over the fixture that separates "read
    /// it" from "read it and shrug".
    #[test]
    fn a_success_cut_short_decodes_the_same_through_send_and_send_tolerating() {
        let c = client(
            &short_body_base(),
            Auth::header("Authorization", "Bearer t"),
        );

        let sent = c
            .send("list cards", c.request("GET", "/lists/L9/cards"))
            .unwrap_err();
        let tolerating = c
            .send_tolerating("list cards", c.request("GET", "/lists/L9/cards"), |_, _| {
                panic!("the predicate must not see a success")
            })
            .unwrap_err();

        assert!(
            matches!(
                sent,
                TestError::Decode {
                    stage: "list cards",
                    ..
                }
            ),
            "a body that ends early is a decode failure, not a transport one: {sent:?}"
        );
        assert_eq!(
            sent, tolerating,
            "send_tolerating must read a success exactly as send does"
        );
    }

    /// The two JSON extraction helpers tag the caller's stage and say what they
    /// expected: a body that is not JSON at all, a body that is valid JSON but the
    /// wrong shape, and an empty body (the `204`-ish reply a write can produce).
    #[test]
    fn decode_json_and_as_array_tag_their_stage() {
        let err = TestError::decode_json("list issues", "<html>nope</html>").unwrap_err();
        let TestError::Decode { stage, reason } = &err else {
            panic!("expected a decode error, got {err:?}");
        };
        assert_eq!(*stage, "list issues");
        assert!(!reason.is_empty(), "the serde reason is carried through");

        assert!(matches!(
            TestError::decode_json("post comment", ""),
            Err(TestError::Decode {
                stage: "post comment",
                ..
            })
        ));

        // Valid JSON of the wrong shape: an object where an array was promised.
        let value = TestError::decode_json("list issues", r#"{"message":"not found"}"#).unwrap();
        let err = TestError::as_array("list issues", &value, "issues").unwrap_err();
        assert_eq!(
            err,
            TestError::Decode {
                stage: "list issues",
                reason: "expected an array of issues".to_string()
            }
        );
        // What `what` buys the operator is a message that names the shape it wanted.
        assert_eq!(
            err.to_string(),
            "list issues: undecodable response (expected an array of issues)"
        );
        // The happy path still yields the array itself.
        let value = TestError::decode_json("list issues", r#"[{"number":4}]"#).unwrap();
        assert_eq!(
            TestError::as_array("list issues", &value, "issues")
                .unwrap()
                .len(),
            1
        );
    }

    /// Read one request off `reader` (start line + headers; the calls below are all
    /// bodiless GETs), returning its target. `None` once the peer hangs up.
    fn read_target(reader: &mut impl BufRead) -> Option<String> {
        let mut start = String::new();
        if reader.read_line(&mut start).ok()? == 0 {
            return None;
        }
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            if line.trim_end().is_empty() {
                break;
            }
        }
        Some(start.trim_end().split(' ').nth(1)?.to_string())
    }

    /// One `200 OK` reply carrying `body`, **without** `Connection: close` — so a
    /// client that pools is offered the socket back.
    fn keep_alive(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        )
    }

    /// Bind a loopback port, accept **exactly one** connection, and answer
    /// `bodies.len()` keep-alive replies down it, handing each request's target
    /// back over the channel. A second dial-out is never accepted, so a client that
    /// declines to reuse the socket surfaces as a failed `recv_timeout` rather than
    /// as a hang. The thread holds the socket open past the assertions so the
    /// pooled entry is not closed under the client mid-test.
    fn one_accept_serving(bodies: Vec<&'static str>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            for body in bodies {
                let Some(target) = read_target(&mut reader) else {
                    return;
                };
                if stream.write_all(keep_alive(body).as_bytes()).is_err() {
                    return;
                }
                stream.flush().ok();
                tx.send(target).ok();
            }
            std::thread::sleep(Duration::from_secs(5));
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    /// Two clients built **independently** against one base share a connection: the
    /// agent is process-wide, keyed by the timeout pair, so the second client's
    /// request rides the socket the first one warmed. The stub accepts once and
    /// never again, so a per-client agent (or a disabled pool) would leave request
    /// #2 unanswered.
    #[test]
    fn two_clients_against_one_base_share_a_pooled_socket() {
        // A deliberately non-default timeout pair: this generation is this test's
        // alone, so a neighbouring test's agent cannot answer for it either way.
        let (connect, read) = (Duration::from_secs(2), Duration::from_secs(3));
        let (base, requests) = one_accept_serving(vec!["[]", r#"{"id":"me1"}"#]);

        let first: HttpClient<TestError> = HttpClient::new(
            &base,
            Auth::header("Authorization", "Bearer a"),
            connect,
            read,
        );
        assert_eq!(first.get("list cards", "/lists/L9/cards").unwrap(), "[]");

        let second: HttpClient<TestError> = HttpClient::new(
            &base,
            // A *different* credential, to pin that sharing a socket does not share
            // an identity: ureq's pool key carries no credential and each request
            // stamps its own.
            Auth::query(vec![("token".to_string(), "b".to_string())]),
            connect,
            read,
        );
        assert_eq!(
            second.get("current user", "/members/me").unwrap(),
            r#"{"id":"me1"}"#
        );

        // Both requests arrived, in order, on the one accepted connection.
        let timeout = Duration::from_secs(5);
        assert_eq!(
            requests.recv_timeout(timeout).expect("request #1 served"),
            "/lists/L9/cards"
        );
        assert_eq!(
            requests.recv_timeout(timeout).expect(
                "request #2 must ride the pooled socket — the stub accepts only one connection"
            ),
            "/members/me?token=b"
        );
    }

    /// The recycle policy over synthetic instants: idle past [`AGENT_MAX_IDLE`]
    /// recycles, age past [`AGENT_MAX_AGE`] recycles however busy the generation
    /// is, and a young freshly-used one does not — each bound checked on both
    /// sides. No clock, no sleeping.
    #[test]
    fn agent_expired_recycles_on_idle_or_age_but_not_a_busy_young_generation() {
        // A base far enough ahead that every `ago` below is representable, whatever
        // the host's uptime — `Instant::now() - 301s` is not, on a freshly booted
        // machine.
        let now = Instant::now() + Duration::from_secs(3600);
        let ago = |d: Duration| now - d;
        let second = Duration::from_secs(1);

        // Idle: a generation nobody has touched, however young.
        let idle = AGENT_MAX_IDLE + second;
        assert!(
            agent_expired(ago(idle), ago(idle), now),
            "idle past the idle bound recycles"
        );
        let fresh_enough = AGENT_MAX_IDLE - second;
        assert!(
            !agent_expired(ago(fresh_enough), ago(fresh_enough), now),
            "idle just inside the bound is kept"
        );

        // Age: a generation in constant use — the live bound on a busy daemon,
        // where the idle rule never fires.
        assert!(
            agent_expired(ago(AGENT_MAX_AGE + second), now, now),
            "age past the age bound recycles even a busy generation"
        );
        assert!(
            !agent_expired(ago(AGENT_MAX_AGE - second), now, now),
            "age just inside the bound is kept"
        );

        // And the common case: young, just used.
        assert!(!agent_expired(ago(second), now, now));
        assert!(!agent_expired(now, now, now));
    }

    /// Bind a loopback port and answer one request after `delay`, closing the
    /// connection so the socket is never pooled. The detached thread self-expires.
    fn delayed_base(delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let _ = read_target(&mut reader);
                std::thread::sleep(delay);
                let reply = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: \
                     application/json\r\nConnection: close\r\n\r\n[]";
                let _ = stream.write_all(reply.as_bytes());
                stream.flush().ok();
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// A call that drags past the installed threshold leaves exactly one line in
    /// the caller's scrollback, naming the stage and the elapsed, on **stdout** —
    /// a slow board is not a fault. A fast call over the same sink says nothing,
    /// and a client with no sink installed (every vendor factory but Trello's)
    /// says nothing however slow the call.
    #[test]
    fn a_slow_call_narrates_one_stdout_line_and_a_fast_one_narrates_none() {
        let threshold = Duration::from_millis(200);
        let sink = RecordingSink::shared();
        let with_log = |base: &str| -> HttpClient<TestError> {
            HttpClient::new(
                base,
                Auth::header("Authorization", "Bearer t"),
                DEFAULT_CONNECT_TIMEOUT,
                DEFAULT_READ_TIMEOUT,
            )
            .with_slow_log(Arc::clone(&sink) as Arc<dyn LogSink>, threshold)
        };

        let slow = with_log(&delayed_base(Duration::from_millis(600)));
        assert_eq!(slow.get("list cards", "/lists/L9/cards").unwrap(), "[]");
        let fast = with_log(&delayed_base(Duration::ZERO));
        assert_eq!(
            fast.get("read comments", "/cards/C1/actions").unwrap(),
            "[]"
        );

        let records = sink.records();
        assert_eq!(
            records.len(),
            1,
            "only the slow call narrates: {:?}",
            sink.trimmed()
        );
        assert_eq!(
            records[0].stream,
            LogStream::Stdout,
            "a slow board is narrated, not diagnosed"
        );
        let line = String::from_utf8_lossy(&records[0].line).into_owned();
        let elapsed = line
            .strip_prefix("afkd: slow forge call: list cards took ")
            .and_then(|rest| rest.strip_suffix("s\n"))
            .and_then(|secs| secs.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("unexpected slow-call line: {line:?}"));
        assert!(
            elapsed >= 0.5,
            "the line reports the real elapsed, got {elapsed}"
        );

        // The default: no sink, no narration, however long the call takes.
        let quiet: HttpClient<TestError> = HttpClient::new(
            delayed_base(Duration::from_millis(600)),
            Auth::header("Authorization", "Bearer t"),
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_READ_TIMEOUT,
        );
        assert_eq!(quiet.get("list cards", "/lists/L9/cards").unwrap(), "[]");
        assert_eq!(
            sink.records().len(),
            1,
            "an unwired client narrates nothing"
        );
    }

    /// One path segment, percent-encoded: the unreserved set passes through and
    /// everything else escapes — a label name with a `/`, a space, a `#`, and
    /// multi-byte text, which is exactly what a by-name removal path would break on.
    #[test]
    fn encode_segment_escapes_everything_outside_the_unreserved_set() {
        assert_eq!(encode_segment("afkd-ready_1.0~x"), "afkd-ready_1.0~x");
        assert_eq!(encode_segment("afkd/ready"), "afkd%2Fready");
        assert_eq!(encode_segment("needs review"), "needs%20review");
        assert_eq!(encode_segment("prio#1"), "prio%231");
        assert_eq!(encode_segment("修复"), "%E4%BF%AE%E5%A4%8D");
        assert_eq!(encode_segment(""), "");
    }
}
