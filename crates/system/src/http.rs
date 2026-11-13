//! The real [`HttpClient`]: `std:http`'s requests (lang-v2 §14.17), sent by afkd itself
//! through one `ureq` agent. A request is not a confined process, so the sandbox's network
//! lists are applied here, to the URL before anything is sent and to every redirect before
//! it is followed: a request goes only where every list names. The check reads the URL, not
//! the address a connection is made to, so it holds when the daemon sends through a proxy.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io;
use std::time::{Duration, Instant};

use afkd_engine::eval::MAX_TEXT;
use afkd_engine::http::{HttpClient, HttpError, HttpRequest, HttpResponse, MAX_REDIRECTS};
use afkd_engine::sandbox::SandboxStack;
use afkd_sandbox::{network_limit, Destination, NetworkLimit};
use ureq::http::{self, HeaderName, HeaderValue, Method, Uri};

/// Sends `std:http`'s requests: a status of 400 or more is an answer, at most
/// [`MAX_REDIRECTS`] redirects are followed, a body over [`MAX_TEXT`] is refused, and the
/// `User-Agent` is `afkd/<version>` unless the call gives one.
pub struct UreqHttp {
    agent: ureq::Agent,
}

// The agent's config holds the proxy, whose URL may carry a password.
impl fmt::Debug for UreqHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UreqHttp").finish_non_exhaustive()
    }
}

impl UreqHttp {
    /// A client that sends through `proxy`, or straight to the server when it is `None`.
    #[must_use]
    pub fn new(proxy: Option<ureq::Proxy>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(MAX_REDIRECTS)
            .max_redirects_will_error(true)
            .allow_non_standard_methods(true)
            .user_agent(format!("afkd/{}", env!("CARGO_PKG_VERSION")))
            .proxy(proxy)
            .build()
            .new_agent();
        Self { agent }
    }

    /// A client that sends through the proxy the daemon's environment names: `*_PROXY`,
    /// minus the hosts `NO_PROXY` lists, as `afkd install`'s fetch does.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(ureq::Proxy::try_from_env())
    }

    /// Runs `request` within `timeout`, the whole call, redirects included.
    fn run(
        &self,
        request: http::Request<impl ureq::AsSendBody>,
        timeout: Duration,
    ) -> Result<http::Response<ureq::Body>, ureq::Error> {
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(Some(timeout))
            .build();
        self.agent.run(request)
    }

    /// Runs one hop of `request` within `timeout`: a redirect is answered as it came, for
    /// [`UreqHttp::follow_listed`] to check before it follows it.
    fn run_hop(
        &self,
        request: http::Request<impl ureq::AsSendBody>,
        timeout: Duration,
    ) -> Result<http::Response<ureq::Body>, ureq::Error> {
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build();
        self.agent.run(request)
    }

    /// Sends `request` from inside `sandbox`, whose lists are `limit`, following each
    /// redirect as ureq would, after `limit` lets it through: at most [`MAX_REDIRECTS`] of
    /// them, all within the request's timeout.
    fn follow_listed(
        &self,
        request: &HttpRequest,
        limit: &NetworkLimit,
        sandbox: &SandboxStack,
    ) -> Result<http::Response<ureq::Body>, HttpError> {
        let deadline = Instant::now() + request.timeout;
        let mut hop = request.clone();
        let mut redirects = 0;
        loop {
            refuse_unlisted(&hop.url, limit, sandbox)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(HttpError::TimedOut {
                    after: request.timeout,
                });
            }
            let builder = built(&hop)?;
            let response = match &hop.body {
                Some(body) => self.run_hop(request_of(builder, body.as_str())?, remaining),
                None => self.run_hop(request_of(builder, ())?, remaining),
            }
            .map_err(|err| no_answer(err, request))?;
            let Some(next) = redirected(&hop, &response)? else {
                return Ok(response);
            };
            if redirects == MAX_REDIRECTS {
                return Err(HttpError::TooManyRedirects);
            }
            redirects += 1;
            hop = next;
        }
    }
}

impl HttpClient for UreqHttp {
    fn send(
        &self,
        request: &HttpRequest,
        sandbox: &SandboxStack,
    ) -> Result<HttpResponse, HttpError> {
        let limit = network_limit(sandbox).map_err(|err| HttpError::Failed(err.to_string()))?;
        // The lists hold whatever the arguments, so a refusal outranks every other error, a
        // zero timeout's included.
        if let Some(limit) = &limit {
            refuse_unlisted(&request.url, limit, sandbox)?;
        }
        if request.timeout.is_zero() {
            return Err(HttpError::TimedOut {
                after: request.timeout,
            });
        }
        let fault = |err| no_answer(err, request);
        let mut response = if let Some(limit) = &limit {
            self.follow_listed(request, limit, sandbox)?
        } else {
            let builder = built(request)?;
            match &request.body {
                Some(body) => self.run(request_of(builder, body.as_str())?, request.timeout),
                None => self.run(request_of(builder, ())?, request.timeout),
            }
            .map_err(fault)?
        };
        // ureq's limit refuses the read after its last allowed byte, so a body of exactly
        // the limit reads under one more, and the length check keeps the limit if that
        // changes.
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_TEXT as u64 + 1)
            .read_to_vec()
            .map_err(fault)?;
        if body.len() > MAX_TEXT {
            return Err(HttpError::TooLarge);
        }
        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in response.headers() {
            let value = String::from_utf8_lossy(value.as_bytes());
            headers
                .entry(name.as_str().to_owned())
                .and_modify(|joined| {
                    joined.push_str(", ");
                    joined.push_str(&value);
                })
                .or_insert_with(|| value.into_owned());
        }
        Ok(HttpResponse {
            status: response.status().as_u16(),
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

/// `Err` when `url` goes where `limit`'s lists do not all name, naming the sandbox whose
/// list refuses it. A URL that names no host goes on, to fail as one where the request is
/// built.
fn refuse_unlisted(
    url: &str,
    limit: &NetworkLimit,
    sandbox: &SandboxStack,
) -> Result<(), HttpError> {
    let Ok(uri) = Uri::try_from(encoded(url)) else {
        return Ok(());
    };
    let Some(host) = uri.host() else {
        return Ok(());
    };
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("https") => 443,
        _ => 80,
    });
    match limit.refusal(&Destination::of(host), port) {
        None => Ok(()),
        Some(level) => Err(HttpError::Confined {
            sandbox: sandbox
                .0
                .get(level)
                .and_then(|p| p.name())
                .map(str::to_owned),
            endpoint: format!("{host}:{port}"),
        }),
    }
}

/// The request a `response` to `hop` redirects to, as ureq 3 follows one, so a request in
/// a sandbox ends as one outside it does: any 3xx but a 304 redirects; a 307 or 308 keeps
/// the method, and after a `POST`, `PUT`, `PATCH` or `DELETE` fails the call, as ureq's
/// `redirect failed`; any other turns every method but `GET` and `HEAD` into a `GET`; and
/// the next request carries no `Authorization`, `Cookie` or `Content-Length`, and no body.
/// `None` when the response is no redirect.
///
/// # Errors
///
/// An [`HttpError`] with ureq's own words for a redirect it would not follow, or one with no
/// `Location` or a malformed one.
fn redirected(
    hop: &HttpRequest,
    response: &http::Response<ureq::Body>,
) -> Result<Option<HttpRequest>, HttpError> {
    let status = response.status();
    if !status.is_redirection() || status == http::StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    let location = response
        .headers()
        .get(http::header::LOCATION)
        .ok_or_else(|| HttpError::Failed("protocol: missing a location header".to_owned()))?;
    let location = String::from_utf8_lossy(location.as_bytes());
    let method = hop.method.as_str();
    let method = if matches!(status.as_u16(), 307 | 308) {
        if matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
            return Err(HttpError::Failed(ureq::Error::RedirectFailed.to_string()));
        }
        method.to_owned()
    } else if matches!(method, "GET" | "HEAD") {
        method.to_owned()
    } else {
        "GET".to_owned()
    };
    let headers = hop
        .headers
        .iter()
        .filter(|(name, _)| {
            !["authorization", "cookie", "content-length"]
                .iter()
                .any(|dropped| name.eq_ignore_ascii_case(dropped))
        })
        .cloned()
        .collect();
    Ok(Some(HttpRequest {
        method,
        url: joined(&hop.url, &location)?,
        headers,
        body: None,
        timeout: hop.timeout,
    }))
}

/// `location` read against `base` as ureq 3 reads a redirect's: a URL with a scheme as it
/// is, one starting with `/` as the base's origin and that path, and any other beside the
/// base's last path segment, `.` and `..` resolved and `..` above the root refused.
///
/// # Errors
///
/// ureq's own words for a `Location` it cannot read against the base.
fn joined(base: &str, location: &str) -> Result<String, HttpError> {
    let bad = || {
        HttpError::Failed(format!(
            "protocol: location header is malformed: {location}"
        ))
    };
    if location
        .parse::<Uri>()
        .is_ok_and(|uri| uri.scheme().is_some())
    {
        return Ok(location.to_owned());
    }
    let base = Uri::try_from(encoded(base)).map_err(|_| bad())?;
    let (Some(scheme), Some(authority)) = (base.scheme_str(), base.authority()) else {
        return Err(bad());
    };
    let path = if location.starts_with('/') {
        location.to_owned()
    } else {
        let mut joiner: Vec<&str> = base.path().split('/').collect();
        if joiner.len() > 1 {
            joiner.pop();
        }
        for segment in location.split('/') {
            match segment {
                "." => {}
                ".." if joiner.len() == 1 => return Err(bad()),
                ".." => {
                    joiner.pop();
                }
                segment => joiner.push(segment),
            }
        }
        joiner.join("/")
    };
    Ok(format!("{scheme}://{authority}{path}"))
}

/// The request's method, URL and headers as an `http` request builder, or the error that
/// names the part that is not one.
fn built(request: &HttpRequest) -> Result<http::request::Builder, HttpError> {
    let method = Method::from_bytes(request.method.as_bytes())
        .map_err(|_| HttpError::Failed(format!("invalid method \"{}\"", request.method)))?;
    let uri = Uri::try_from(encoded(&request.url))
        .map_err(|err| HttpError::Failed(format!("invalid url \"{}\": {err}", request.url)))?;
    let mut builder = http::Request::builder().method(method).uri(uri);
    for (name, value) in &request.headers {
        let header = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| HttpError::Failed(format!("invalid header name \"{name}\"")))?;
        let value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| HttpError::Failed(format!("invalid value for header \"{name}\"")))?;
        builder = builder.header(header, value);
    }
    Ok(builder)
}

/// `url` with each space and each byte of a character past ASCII percent-encoded, as a
/// browser sends a path or query written in any script: `/rader/日本?q=a b` goes out as
/// `/rader/%E6%97%A5%E6%9C%AC?q=a%20b`.
fn encoded(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for byte in url.bytes() {
        if byte == b' ' || !byte.is_ascii() {
            let _ = write!(out, "%{byte:02X}");
        } else {
            out.push(char::from(byte));
        }
    }
    out
}

/// `builder`'s request with `body`. Every part was checked as it was built, so a fault is
/// one the builder found itself.
fn request_of<S>(builder: http::request::Builder, body: S) -> Result<http::Request<S>, HttpError> {
    builder
        .body(body)
        .map_err(|err| HttpError::Failed(err.to_string()))
}

/// Why `request` got no answer, from the client's error.
fn no_answer(err: ureq::Error, request: &HttpRequest) -> HttpError {
    match err {
        ureq::Error::Timeout(_) => HttpError::TimedOut {
            after: request.timeout,
        },
        ureq::Error::TooManyRedirects => HttpError::TooManyRedirects,
        ureq::Error::BodyExceedsLimit(_) => HttpError::TooLarge,
        ureq::Error::HostNotFound => HttpError::Failed("host not found".to_owned()),
        ureq::Error::Io(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
            HttpError::Failed("connection refused".to_owned())
        }
        ureq::Error::BadUri(reason) => {
            HttpError::Failed(format!("invalid url \"{}\": {reason}", request.url))
        }
        other => HttpError::Failed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    use afkd_engine::http::host_of;
    use afkd_engine::sandbox::SandboxPolicy;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};

    use super::*;

    /// A loopback server that answers each connection in turn with the next of `answers`,
    /// then closes it, and hands back every request it read, head and body, as text.
    fn serve(answers: Vec<Vec<u8>>) -> (String, thread::JoinHandle<Vec<String>>) {
        serve_on(TcpListener::bind("127.0.0.1:0").unwrap(), answers)
    }

    /// [`serve`] on `listener`.
    fn serve_on(
        listener: TcpListener,
        answers: Vec<Vec<u8>>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            answers
                .into_iter()
                .map(|answer| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = read_request(&mut stream);
                    // A client that has stopped reading, past a limit, may close first.
                    let _ = stream.write_all(&answer);
                    request
                })
                .collect()
        });
        (base, server)
    }

    /// One request off `stream`: its head, then as many body bytes as it says it has.
    fn read_request(stream: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut byte = [0; 1];
        while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
            request.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&request).into_owned();
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map_or(0, |(_, value)| value.trim().parse().unwrap());
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        request.extend(body);
        String::from_utf8(request).unwrap()
    }

    /// A response of `status`, with `headers` and `body`, that closes its connection.
    fn answer(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
        let mut head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
        let _ = write!(head, "content-length: {}\r\n", body.len());
        for header in headers {
            let _ = write!(head, "{header}\r\n");
        }
        head.push_str("\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// A request of `method` to `url` with `headers` and `body`, under 5 s.
    fn request(
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> HttpRequest {
        HttpRequest {
            method: method.to_owned(),
            url: url.to_owned(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.map(str::to_owned),
            timeout: Duration::from_secs(5),
        }
    }

    fn get(url: &str) -> HttpRequest {
        request("GET", url, &[], None)
    }

    /// A sandbox declared `name` whose own `network` lists `entries`, or that sets none.
    fn sandbox(name: &str, network: Option<&[&str]>) -> SandboxPolicy {
        let entries = network
            .map(|entries| SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::List(
                    entries.iter().map(ToString::to_string).collect(),
                )),
                block: None,
            })
            .into_iter()
            .chain([SettingsEntry {
                key: "read_write".into(),
                line: 2,
                value: Some(SettingsValue::Scalar("/srv/déploiement".into())),
                block: None,
            }])
            .collect();
        SandboxPolicy::new(SettingsTree::from_entries(entries)).named(name)
    }

    fn unconfined() -> SandboxStack {
        SandboxStack::default()
    }

    fn client() -> UreqHttp {
        UreqHttp::new(None)
    }

    /// A listener no request should reach, and its URL.
    fn untouched() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/ping", listener.local_addr().unwrap());
        (listener, url)
    }

    #[track_caller]
    fn assert_untouched(listener: &TcpListener) {
        let accepted = listener.accept().map(|_| ());
        assert_eq!(
            accepted.map_err(|err| err.kind()),
            Err(io::ErrorKind::WouldBlock),
            "a connection was made"
        );
    }

    #[test]
    fn a_request_reaches_the_wire_with_its_method_headers_and_body() {
        let (base, server) = serve(vec![answer("200 OK", &[], b"{\"ok\":\"\xe6\x97\xa5\"}")]);
        let body = "{\"namn\": \"Åsa — 日本 ✓\"}";
        let sent = request(
            "PATCH",
            &format!("{base}/v1/rader/日本?q=a b"),
            &[("x-note", "日本 ✓"), ("content-type", "application/json")],
            Some(body),
        );
        let response = client().send(&sent, &unconfined()).unwrap();
        assert_eq!(
            (response.status, response.body.as_str()),
            (200, "{\"ok\":\"日\"}")
        );
        let [wire] = server.join().unwrap().try_into().unwrap();
        let (head, sent_body) = wire.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        assert_eq!(
            lines.next(),
            Some("PATCH /v1/rader/%E6%97%A5%E6%9C%AC?q=a%20b HTTP/1.1")
        );
        let headers: Vec<&str> = lines.collect();
        for want in [
            "x-note: 日本 ✓",
            "content-type: application/json",
            &format!("user-agent: afkd/{}", env!("CARGO_PKG_VERSION")),
            &format!("content-length: {}", body.len()),
        ] {
            assert!(
                headers.iter().any(|h| h.eq_ignore_ascii_case(want)),
                "{want} not in {headers:?}"
            );
        }
        assert_eq!(sent_body, body);
    }

    #[test]
    fn a_get_sends_no_body_and_a_given_user_agent_replaces_afkds() {
        let (base, server) = serve(vec![answer("204 No Content", &[], b"")]);
        let sent = request("GET", &base, &[("User-Agent", "kanban-sync/2 ✓")], None);
        let response = client().send(&sent, &unconfined()).unwrap();
        assert_eq!(response.status, 204);
        let [wire] = server.join().unwrap().try_into().unwrap();
        let head = wire.to_ascii_lowercase();
        assert!(head.starts_with("get / http/1.1\r\n"), "{wire}");
        assert!(
            wire.contains("kanban-sync/2 ✓") && !head.contains("afkd/"),
            "{wire}"
        );
        assert!(
            !head.contains("content-length") && !head.contains("content-type"),
            "{wire}"
        );
    }

    #[test]
    fn a_status_of_400_or_more_is_an_answer_with_its_body() {
        for (status, body) in [
            (
                "404 Not Found",
                "{\"message\": \"Not Found — 見つかりません\"}",
            ),
            ("500 Internal Server Error", ""),
            ("418 I'm a teapot", "short and stout"),
        ] {
            let (base, server) = serve(vec![answer(status, &[], body.as_bytes())]);
            let response = client().send(&get(&base), &unconfined()).unwrap();
            let code: u16 = status[..3].parse().unwrap();
            assert_eq!((response.status, response.body.as_str()), (code, body));
            server.join().unwrap();
        }
    }

    #[test]
    fn headers_are_lower_case_a_repeated_one_joined_and_a_body_read_lossily() {
        let headers = [
            "Set-Cookie: a=1",
            "X-Note: 日本 ✓",
            "set-cookie: b=2",
            "Content-Type: application/octet-stream",
        ];
        let (base, server) = serve(vec![answer("200 OK", &headers, b"\xffok\xfe")]);
        let response = client().send(&get(&base), &unconfined()).unwrap();
        server.join().unwrap();
        assert_eq!(response.body, "\u{fffd}ok\u{fffd}");
        let header = |name: &str| response.headers.get(name).map(String::as_str);
        assert_eq!(header("set-cookie"), Some("a=1, b=2"));
        assert_eq!(header("x-note"), Some("日本 ✓"));
        assert_eq!(header("content-type"), Some("application/octet-stream"));
        assert_eq!(header("connection"), Some("close"));
        assert!(response
            .headers
            .keys()
            .all(|name| *name == name.to_ascii_lowercase()));
    }

    #[test]
    fn a_request_goes_only_where_every_list_names() {
        // Each refusal names the sandbox whose list does not name where it goes; a request
        // every list names, and one from no sandbox at all, is sent.
        for (stack, refusal) in [
            (
                vec![sandbox("offline", Some(&[]))],
                "not sent: sandbox \"offline\" does not list 127.0.0.1:{port}",
            ),
            (
                vec![sandbox("away", Some(&["api.example.com:443", "*:80"]))],
                "not sent: sandbox \"away\" does not list 127.0.0.1:{port}",
            ),
            (
                vec![
                    sandbox("wide", Some(&["localhost:*"])),
                    sandbox("offline", Some(&[])),
                ],
                "not sent: sandbox \"offline\" does not list 127.0.0.1:{port}",
            ),
            (
                vec![
                    sandbox("outer", Some(&["localhost:1"])),
                    sandbox("inner", Some(&["localhost:*"])),
                ],
                "not sent: sandbox \"outer\" does not list 127.0.0.1:{port}",
            ),
            (
                vec![sandbox("jail", None)],
                "not sent: sandbox \"jail\" does not list 127.0.0.1:{port}",
            ),
        ] {
            let (listener, url) = untouched();
            let port = listener.local_addr().unwrap().port().to_string();
            let err = client().send(&get(&url), &SandboxStack(stack)).unwrap_err();
            assert_eq!(err.to_string(), refusal.replace("{port}", &port));
            assert_untouched(&listener);
        }
        // Hold the port across the cases, so no other test's bind is handed it in between.
        // The listener blocks, as each case's clone shares its flags and must wait to accept.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let listed = format!("localhost:{port}");
        for stack in [
            vec![sandbox("wide", Some(&["localhost:*"]))],
            vec![sandbox("one", Some(&[listed.as_str()]))],
            vec![
                sandbox("wide", Some(&["localhost:*"])),
                sandbox("files", None),
            ],
            vec![],
        ] {
            let (base, server) = serve_on(
                listener.try_clone().unwrap(),
                vec![answer("200 OK", &[], b"pong")],
            );
            let response = client().send(&get(&base), &SandboxStack(stack)).unwrap();
            assert_eq!((response.status, response.body.as_str()), (200, "pong"));
            assert_eq!(server.join().unwrap().len(), 1);
        }
    }

    #[test]
    fn a_star_never_reaches_the_loopback() {
        // `*:P` names every host at P but the machine's own loopback, which a `.localhost`
        // name is too, however the resolver would map it.
        let (listener, url) = untouched();
        let port = listener.local_addr().unwrap().port();
        let star = format!("*:{port}");
        let jail = SandboxStack(vec![sandbox("jail", Some(&[star.as_str()]))]);
        for host in ["127.0.0.1", "localhost", "x.localhost"] {
            let at = url.replace("127.0.0.1", host);
            let err = client().send(&get(&at), &jail).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("not sent: sandbox \"jail\" does not list {host}:{port}"),
                "{host}"
            );
        }
        assert_untouched(&listener);
    }

    #[test]
    fn the_loopback_by_any_name_is_a_localhost_entry() {
        let jail = SandboxStack(vec![sandbox("jail", Some(&["localhost:*"]))]);
        for host in ["127.0.0.1", "localhost"] {
            let (base, server) = serve(vec![answer("200 OK", &[], b"hit")]);
            let port = base.rsplit(':').next().unwrap();
            let url = format!("http://{host}:{port}/x");
            let response = client().send(&get(&url), &jail).unwrap();
            assert_eq!(response.body, "hit", "{host}");
            server.join().unwrap();
        }
    }

    #[test]
    fn a_redirect_is_followed_only_where_the_lists_name() {
        let jail = || {
            SandboxStack(vec![sandbox(
                "jail",
                Some(&["localhost:*", "api.example.com:443"]),
            )])
        };
        // Within the list, a redirect chain is followed as ureq follows one.
        let (base, server) = serve(vec![
            answer("302 Found", &["location: /hop/1"], b""),
            answer("301 Moved Permanently", &["location: two"], b""),
            answer("200 OK", &[], b"framme"),
        ]);
        let response = client()
            .send(&get(&format!("{base}/a/b")), &jail())
            .unwrap();
        assert_eq!((response.status, response.body.as_str()), (200, "framme"));
        let requests = server.join().unwrap();
        assert!(requests[1].starts_with("GET /hop/1 "), "{}", requests[1]);
        assert!(requests[2].starts_with("GET /hop/two "), "{}", requests[2]);

        // A redirect off the list is refused after the first answer, and nothing is sent
        // where it points.
        let (listener, unlisted) = untouched();
        drop(listener);
        let off_list = unlisted.replace("127.0.0.1", "elsewhere.example");
        let (base, server) = serve(vec![answer(
            "302 Found",
            &[&format!("location: {off_list}")],
            b"",
        )]);
        let err = client().send(&get(&base), &jail()).unwrap_err();
        let endpoint = host_of(&off_list).to_owned();
        assert_eq!(
            err.to_string(),
            format!("not sent: sandbox \"jail\" does not list {endpoint}")
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_redirect_ends_inside_a_sandbox_as_outside_one() {
        // (label, method, path asked, answers in turn).
        type Fixture = (&'static str, &'static str, &'static str, Vec<Vec<u8>>);
        // afkd follows a sandboxed request's redirects itself, to check each one, and ureq an
        // unsandboxed one's: every fixture runs down both paths, and the call's end and the
        // requests the server saw are the same.
        let jail = || SandboxStack(vec![sandbox("jail", Some(&["localhost:*"]))]);
        let redirect = |status: &str, to: &str| answer(status, &[&format!("location: {to}")], b"");
        let ok = || answer("200 OK", &[], b"framme");
        let headers = [
            ("authorization", "Bearer s3cret"),
            ("cookie", "a=1"),
            ("x-keep", "日本"),
        ];
        let fixtures: Vec<Fixture> = vec![
            (
                "301 after a POST",
                "POST",
                "/a/b",
                vec![redirect("301 Moved Permanently", "/c"), ok()],
            ),
            (
                "302 after a POST",
                "POST",
                "/a/b",
                vec![redirect("302 Found", "c"), ok()],
            ),
            (
                "303 after a POST",
                "POST",
                "/a/b",
                vec![redirect("303 See Other", "?q=1"), ok()],
            ),
            (
                "307 after a GET",
                "GET",
                "/a/b",
                vec![redirect("307 Temporary Redirect", "../c"), ok()],
            ),
            (
                "307 after a POST",
                "POST",
                "/a/b",
                vec![redirect("307 Temporary Redirect", "/c")],
            ),
            (
                "308 after a DELETE",
                "DELETE",
                "/a",
                vec![redirect("308 Permanent Redirect", "/c")],
            ),
            (
                "a //host path",
                "GET",
                "/a/b",
                vec![redirect("302 Found", "//c/d"), ok()],
            ),
            (
                "a URL in the query",
                "GET",
                "/a/b",
                vec![redirect("302 Found", "/next?u=http://x"), ok()],
            ),
            (
                "above the root",
                "GET",
                "/a",
                vec![redirect("302 Found", "../../c")],
            ),
            (
                "no location",
                "GET",
                "/a",
                vec![answer("302 Found", &[], b"")],
            ),
            (
                "a 304 is an answer",
                "GET",
                "/a",
                vec![answer("304 Not Modified", &[], b"")],
            ),
            (
                "ten hops",
                "GET",
                "/",
                (1..=10)
                    .map(|hop| redirect("302 Found", &format!("/hop/{hop}")))
                    .chain([ok()])
                    .collect(),
            ),
            (
                "eleven hops",
                "GET",
                "/",
                (1..=11)
                    .map(|hop| redirect("302 Found", &format!("/hop/{hop}")))
                    .collect(),
            ),
        ];
        let absolute = |base: &str| redirect("302 Found", &format!("{base}/abs"));
        for (label, method, path, answers) in fixtures {
            let mut ends = Vec::new();
            for stack in [unconfined(), jail()] {
                let (base, server) = serve(answers.clone());
                let body = (method == "POST").then_some("{\"a\": 1}");
                let sent = request(method, &format!("{base}{path}"), &headers, body);
                let end = client().send(&sent, &stack).map(|r| (r.status, r.body));
                let seen: Vec<String> = server
                    .join()
                    .unwrap()
                    .iter()
                    .map(|request| {
                        let mut lines: Vec<&str> = request.lines().collect();
                        lines.retain(|line| !line.to_ascii_lowercase().starts_with("host:"));
                        lines.join("\n").to_ascii_lowercase()
                    })
                    .collect();
                ends.push((end, seen));
            }
            assert_eq!(ends[0], ends[1], "{label}: outside, then inside");
        }
        // An absolute Location to the same server, which the base's port makes per run.
        let mut ends = Vec::new();
        for stack in [unconfined(), jail()] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (_, server) = serve_on(listener, vec![absolute(&base), ok()]);
            let end = client()
                .send(&get(&format!("{base}/a")), &stack)
                .map(|r| r.status);
            let seen = server.join().unwrap().len();
            ends.push((end, seen));
        }
        assert_eq!(ends[0], ends[1], "an absolute Location");
        assert_eq!(ends[0], (Ok(200), 2));
    }

    #[test]
    fn eleven_redirects_inside_a_sandbox_are_an_error() {
        let jail = SandboxStack(vec![sandbox("jail", Some(&["localhost:*"]))]);
        let answers = (1..=11)
            .map(|hop| answer("302 Found", &[&format!("location: /hop/{hop}")], b""))
            .collect();
        let (base, server) = serve(answers);
        assert_eq!(
            client().send(&get(&base), &jail),
            Err(HttpError::TooManyRedirects)
        );
        assert_eq!(server.join().unwrap().len(), 11);
    }

    #[test]
    fn the_lists_hold_when_the_daemon_sends_through_a_proxy() {
        // The proxy is a loopback server: an unlisted request never reaches it, and a listed
        // one goes through it.
        let (proxy, _) = untouched();
        let port = proxy.local_addr().unwrap().port();
        let through = || {
            UreqHttp::new(Some(
                ureq::Proxy::new(&format!("http://127.0.0.1:{port}")).unwrap(),
            ))
        };
        let away = SandboxStack(vec![sandbox("away", Some(&["api.example.com:443"]))]);
        let err = through()
            .send(&get("http://elsewhere.example/v1"), &away)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "not sent: sandbox \"away\" does not list elsewhere.example:80"
        );
        assert_untouched(&proxy);

        // ureq tunnels through the proxy: a CONNECT to where the URL points, then the
        // request inside it. Serve on the same listener, so the proxy keeps its port from
        // the refused request to the listed one, and let it block to wait for the tunnel.
        let listed = SandboxStack(vec![sandbox("listed", Some(&["listed.example:80"]))]);
        proxy.set_nonblocking(false).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = proxy.accept().unwrap();
            let connect = read_request(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .unwrap();
            let inner = read_request(&mut stream);
            stream.write_all(&answer("200 OK", &[], b"via")).unwrap();
            (connect, inner)
        });
        let response = through()
            .send(&get("http://listed.example/v1"), &listed)
            .unwrap();
        assert_eq!(response.body, "via");
        let (connect, inner) = server.join().unwrap();
        assert!(
            connect.starts_with("CONNECT listed.example:80 "),
            "{connect}"
        );
        assert!(inner.starts_with("GET /v1 "), "{inner}");
    }

    #[test]
    fn zero_timeout_inside_an_offline_sandbox_reports_the_sandbox() {
        let (listener, url) = untouched();
        let mut sent = get(&url);
        sent.timeout = Duration::ZERO;
        let offline = SandboxStack(vec![sandbox("offline", Some(&[]))]);
        let endpoint = host_of(&url).to_owned();
        assert_eq!(
            client().send(&sent, &offline),
            Err(HttpError::Confined {
                sandbox: Some("offline".into()),
                endpoint,
            })
        );
        assert_eq!(
            client().send(&sent, &unconfined()),
            Err(HttpError::TimedOut {
                after: Duration::ZERO
            })
        );
        assert_untouched(&listener);
    }

    #[test]
    fn ten_redirects_are_followed_and_an_eleventh_is_an_error() {
        let chain = |redirects: usize, last: Vec<u8>| {
            let mut answers: Vec<Vec<u8>> = (1..=redirects)
                .map(|hop| answer("302 Found", &[&format!("location: /hop/{hop}")], b""))
                .collect();
            answers.push(last);
            answers
        };
        let (base, server) = serve(chain(10, answer("200 OK", &[], b"framme")));
        let response = client().send(&get(&base), &unconfined()).unwrap();
        assert_eq!((response.status, response.body.as_str()), (200, "framme"));
        let requests = server.join().unwrap();
        assert!(requests[10].starts_with("GET /hop/10 "), "{}", requests[10]);

        let too_many = answer("302 Found", &["location: /hop/11"], b"");
        let (base, server) = serve(chain(10, too_many));
        let err = client().send(&get(&base), &unconfined()).unwrap_err();
        assert_eq!(err, HttpError::TooManyRedirects);
        assert_eq!(err.to_string(), "more than 10 redirects");
        assert_eq!(server.join().unwrap().len(), 11);
    }

    #[test]
    fn body_of_exactly_the_limit_is_read() {
        let (base, server) = serve(vec![answer("200 OK", &[], &vec![b'a'; MAX_TEXT])]);
        let response = client().send(&get(&base), &unconfined()).unwrap();
        assert_eq!(response.body.len(), MAX_TEXT);
        server.join().unwrap();
    }

    #[test]
    fn body_one_byte_over_the_limit_is_too_large() {
        let (base, server) = serve(vec![answer("200 OK", &[], &vec![b'a'; MAX_TEXT + 1])]);
        let err = client().send(&get(&base), &unconfined()).unwrap_err();
        assert_eq!(err, HttpError::TooLarge);
        assert_eq!(
            err.to_string(),
            "the response body is over the 16 MiB limit"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_chunked_body_one_byte_over_the_limit_is_too_large() {
        // No length up front, so the limit is met only as the body is read.
        let mut chunked =
            b"HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
        let chunk = vec![b'a'; 1 << 20];
        for _ in 0..16 {
            chunked.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            chunked.extend_from_slice(&chunk);
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"1\r\na\r\n0\r\n\r\n");
        let (base, server) = serve(vec![chunked]);
        let err = client().send(&get(&base), &unconfined()).unwrap_err();
        assert_eq!(err, HttpError::TooLarge);
        server.join().unwrap();
    }

    #[test]
    fn a_server_that_never_answers_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/slow", listener.local_addr().unwrap());
        let (done, held) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            // Hold the connection open, unanswered, until the client has given up.
            let _ = held.recv();
        });
        let mut sent = get(&url);
        sent.timeout = Duration::from_millis(200);
        let err = client().send(&sent, &unconfined()).unwrap_err();
        done.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(
            err,
            HttpError::TimedOut {
                after: Duration::from_millis(200)
            }
        );
        assert_eq!(err.to_string(), "no answer within 200ms");
    }

    #[test]
    fn a_closed_port_is_connection_refused() {
        use nix::sys::socket::{
            bind, getsockname, socket, AddressFamily, SockFlag, SockType, SockaddrIn,
        };
        use std::os::fd::AsRawFd;

        // Bound but never listening: a connect to it is refused, and while it is held the
        // kernel gives its port to no other test's bind.
        let held = socket(
            AddressFamily::Inet,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .unwrap();
        bind(held.as_raw_fd(), &SockaddrIn::new(127, 0, 0, 1, 0)).unwrap();
        let port = getsockname::<SockaddrIn>(held.as_raw_fd()).unwrap().port();
        let err = client()
            .send(&get(&format!("http://127.0.0.1:{port}/")), &unconfined())
            .unwrap_err();
        assert_eq!(err, HttpError::Failed("connection refused".into()));
        drop(held);
    }

    #[test]
    fn a_request_that_is_not_one_names_what_is_wrong() {
        let (listener, url) = untouched();
        for (sent, message) in [
            (
                request("GET", &url, &[("bad name", "x")], None),
                "invalid header name \"bad name\"".to_owned(),
            ),
            (
                request("GET", &url, &[("x-line", "a\nb")], None),
                "invalid value for header \"x-line\"".to_owned(),
            ),
            (
                request("GE T", &url, &[], None),
                "invalid method \"GE T\"".to_owned(),
            ),
        ] {
            let err = client().send(&sent, &unconfined()).unwrap_err();
            assert_eq!(err.to_string(), message);
        }
        assert_untouched(&listener);
        let err = client()
            .send(&get("api.example.com/v1"), &unconfined())
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("invalid url \"api.example.com/v1\""),
            "{err}"
        );
    }
}
