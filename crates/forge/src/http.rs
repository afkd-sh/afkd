//! The vendor-blind HTTP request/response spine the forge clients share: one
//! timeout-configured agent, absolute-URL construction off an already-resolved API
//! root, credential stamping, the send-and-decode path, the JSON extraction
//! helpers, and the status/transport/decode error mapping.
//!
//! What the spine deliberately does *not* own is as load-bearing as what it does.
//! It never resolves a host, never appends an API-version prefix and never trims a
//! configured base — the caller hands it a **finished** API root, so no
//! normalization semantics change hands. It names no endpoint either:
//! [`HttpClient::request`] hands the [`ureq::Request`] back so the caller adds its
//! own `.query(…)` pairs in plain sight, which is what keeps the built URL visible
//! on the wire to a loopback responder rather than hidden behind an abstraction.
//! And the failure vocabulary is the caller's: it implements [`HttpError`] on its
//! own error type, so the spine constructs errors it cannot name.
//!
//! The credential ([`Auth`]) is the one thing the spine *does* stamp for the
//! caller, and it stamps it in exactly one place ([`HttpClient::request`]) — so a
//! vendor whose credential rides the **URL** (`?key=…&token=…`) never names it at
//! an endpoint. That shape is why [`transport_reason`] builds its diagnostic from
//! `ureq::Transport`'s structured `kind`/`message` instead of its `Display`: the
//! `Display` appends the failed request's URL, which for a query credential *is*
//! the secret. Keeping the reason URL-free is a rule the spine enforces once for
//! every caller rather than one each caller has to remember.

use std::marker::PhantomData;
use std::time::Duration;

use serde_json::Value;

/// How long a forge call waits to establish a connection before giving up. A
/// wedged socket must not park a unit thread forever (it would never reach the
/// in-flight slot release), so even the "healthy" budget is finite.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a forge call waits for the response (read/write) before giving up. A
/// stalled response degrades to a transport error the trigger's wind-down already
/// releases the slot past.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The credential stamped on every request, in whichever of the two shapes the
/// vendor's API takes. The caller names the pair(s), so the spine stamps a
/// credential it cannot name.
///
/// A [`Query`](Self::Query) credential rides the **URL**, which is what makes
/// [`transport_reason`]'s URL-free rule load-bearing rather than merely tidy: a
/// diagnostic built from `ureq::Transport`'s `Display` would fold a live key and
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
/// loop and the background unit threads it launches.
pub struct HttpClient<E> {
    base: String,
    auth: Auth,
    /// A timeout-configured agent: every call rides finite connect/read/write
    /// budgets so a wedged forge request becomes an error rather than a hang.
    agent: ureq::Agent,
    _err: PhantomData<fn() -> E>,
}

impl<E: HttpError> HttpClient<E> {
    /// A client against an **already-resolved** API root `base` (nothing here trims
    /// or suffixes it), stamping `auth` on every request, with explicit
    /// connect/read timeouts. The `read` budget bounds the write side too.
    pub fn new(base: impl Into<String>, auth: Auth, connect: Duration, read: Duration) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(connect)
            .timeout_read(read)
            .timeout_write(read)
            // Disable connection pooling. ureq clears a pooled socket's read
            // timeout in `Stream::reset` and only re-arms one for a fresh
            // connect or an overall `.timeout()` deadline — so a *recycled*
            // connection reads unbounded and one silent peer parks the thread
            // forever. With no idle pool every call is a fresh connect, which
            // arms `timeout_read` above, so the read budget holds on every
            // request (and peer-closed sockets are dropped, not left CLOSE-WAIT).
            .max_idle_connections(0)
            .build();
        Self {
            base: base.into(),
            auth,
            agent,
            _err: PhantomData,
        }
    }

    /// The API root every request is built off, as the caller handed it over.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// A `method` request for the base-relative `path`, with the credential already
    /// stamped — as a header, or as the leading query pairs. Handed back unexecuted
    /// so the caller appends its own `.query(k, v)` pairs (after the credential's)
    /// before passing it to [`send`](Self::send) or [`send_json`](Self::send_json).
    pub fn request(&self, method: &str, path: &str) -> ureq::Request {
        let req = self.agent.request(method, &format!("{}{path}", self.base));
        match &self.auth {
            Auth::Header { name, value } => req.set(name, value),
            Auth::Query(pairs) => pairs.iter().fold(req, |req, (k, v)| req.query(k, v)),
        }
    }

    /// GET `path` with the credential, returning the body text.
    pub fn get(&self, stage: &'static str, path: &str) -> Result<String, E> {
        self.send(stage, self.request("GET", path))
    }

    /// Execute a built request, mapping ureq's outcome onto an `E` and reading the
    /// body text. Kept generic over the verb so each endpoint reads as one call.
    pub fn send(&self, stage: &'static str, req: ureq::Request) -> Result<String, E> {
        map_outcome(stage, req.call())
    }

    /// Send a JSON `payload` as the request body with the right content type,
    /// mapping the outcome onto an `E` and reading the body text. We serialize via
    /// `serde_json` and `send_string` rather than ureq's `send_json` (which needs
    /// ureq's `json` feature), keeping the dep set minimal.
    pub fn send_json(
        &self,
        stage: &'static str,
        req: ureq::Request,
        payload: &Value,
    ) -> Result<String, E> {
        let result = req
            .set("Content-Type", "application/json")
            .send_string(&payload.to_string());
        map_outcome(stage, result)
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
        req: ureq::Request,
        tolerate: impl Fn(u16, &str) -> bool,
    ) -> Result<String, E> {
        match req.call() {
            Err(ureq::Error::Status(status, resp)) => {
                // `map_outcome` discards a non-success body; this is the one path
                // that needs it, so it reads the body itself. An unreadable body is
                // an empty one — a fault the predicate cannot recognize, so it
                // stays an error.
                let body = resp.into_string().unwrap_or_default();
                if tolerate(status, &body) {
                    Ok(body)
                } else {
                    Err(E::status(stage, status))
                }
            }
            other => map_outcome(stage, other),
        }
    }
}

/// Map ureq's request outcome onto the caller's error vocabulary, reading a
/// successful response to text (a premature EOF mid-body is a decode failure, not a
/// transport one — the status line already arrived).
fn map_outcome<E: HttpError>(
    stage: &'static str,
    result: Result<ureq::Response, ureq::Error>,
) -> Result<String, E> {
    match result {
        Ok(resp) => resp
            .into_string()
            .map_err(|e| E::decode(stage, &e.to_string())),
        Err(ureq::Error::Status(status, _)) => Err(E::status(stage, status)),
        Err(ureq::Error::Transport(t)) => Err(E::transport(stage, transport_reason(&t))),
    }
}

/// A transport failure's reason, built **without** the request URL.
///
/// `ureq::Transport`'s own `Display` appends the failed request's URL, so
/// `t.to_string()` would fold a [`Auth::Query`] credential — a live key and token —
/// into an error the caller logs. Building the reason from the structured
/// `kind`/`message` instead keeps the diagnostic ("Connection Failed: Connect
/// error") and drops the URL, so no secret reaches a log line whichever credential
/// shape the caller stamped.
fn transport_reason(t: &ureq::Transport) -> String {
    match t.message() {
        Some(message) => format!("{}: {message}", t.kind()),
        None => t.kind().to_string(),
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
    use std::fmt;
    use std::net::TcpListener;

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
        // `%2F`, the spaces `+`, and the multi-byte text its UTF-8 bytes — none of
        // it reaching the routed path, which stays bare.
        assert_eq!(
            seen[0].target,
            "/repos/acme/widgets/issues?labels=afkd%2Fready&q=%E4%BF%AE%E5%A4%8D+%E2%80%94+na%C3%AFve",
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
            "/lists/L9/cards?key=KEY%2F1+b&token=TOK-%E4%BF%AE%E5%A4%8D\
             &checklists=all&q=%E4%BF%AE%E5%A4%8D+%E2%80%94+na%C3%AFve",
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
