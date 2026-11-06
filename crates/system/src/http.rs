//! The real [`HttpClient`]: `std:http`'s requests (lang-v2 §14.17), sent by afkd itself
//! through one `ureq` agent. A request is not a confined process, so the sandbox's network
//! rule is applied here, before anything is sent: under a composed `off` or `loopback`
//! nothing leaves, and only `host`, or no sandbox at all, sends.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io;
use std::time::Duration;

use afkd_engine::eval::MAX_TEXT;
use afkd_engine::http::{HttpClient, HttpError, HttpRequest, HttpResponse, MAX_REDIRECTS};
use afkd_engine::sandbox::SandboxStack;
use afkd_sandbox::{network_limit, NetworkLimit, NetworkMode};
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
}

impl HttpClient for UreqHttp {
    fn send(
        &self,
        request: &HttpRequest,
        sandbox: &SandboxStack,
    ) -> Result<HttpResponse, HttpError> {
        // The network rule holds whatever the arguments, so a refusal outranks every other
        // error, a zero timeout's included.
        refuse_confined(sandbox)?;
        if request.timeout.is_zero() {
            return Err(HttpError::TimedOut {
                after: request.timeout,
            });
        }
        let builder = built(request)?;
        let fault = |err| no_answer(err, request);
        let mut response = match &request.body {
            Some(body) => self.run(request_of(builder, body.as_str())?, request.timeout),
            None => self.run(request_of(builder, ())?, request.timeout),
        }
        .map_err(fault)?;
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

/// `Err` when `sandbox` composes to a network a request may not use: `off`, or
/// `loopback`, which is the sandbox's own and not the host's. Names the sandbox whose own
/// setting decided it.
fn refuse_confined(sandbox: &SandboxStack) -> Result<(), HttpError> {
    match network_limit(sandbox).map_err(|err| HttpError::Failed(err.to_string()))? {
        None
        | Some(NetworkLimit {
            mode: NetworkMode::Host,
            ..
        }) => Ok(()),
        Some(NetworkLimit { mode, level }) => Err(HttpError::Confined {
            sandbox: sandbox
                .0
                .get(level)
                .and_then(|p| p.name())
                .map(str::to_owned),
            network: mode.name(),
        }),
    }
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

    use afkd_engine::sandbox::SandboxPolicy;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};

    use super::*;

    /// A loopback server that answers each connection in turn with the next of `answers`,
    /// then closes it, and hands back every request it read, head and body, as text.
    fn serve(answers: Vec<Vec<u8>>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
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

    /// A sandbox declared `name` whose own `network` is `mode`, or that sets none.
    fn sandbox(name: &str, network: Option<&str>) -> SandboxPolicy {
        let entries = network
            .map(|mode| SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::Scalar(mode.into())),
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
    fn each_network_sends_or_refuses_as_the_sandbox_composes() {
        // `off` and `loopback` send nothing, naming the sandbox that decided; `host`, and no
        // sandbox at all, send.
        for (stack, refusal) in [
            (
                vec![sandbox("offline", Some("off"))],
                "not sent: sandbox \"offline\" has network off",
            ),
            (
                vec![sandbox("lab", Some("loopback"))],
                "not sent: sandbox \"lab\" has network loopback, which reaches only the \
                 sandbox's own loopback",
            ),
            (
                vec![
                    sandbox("wide", Some("host")),
                    sandbox("offline", Some("off")),
                ],
                "not sent: sandbox \"offline\" has network off",
            ),
            (
                vec![
                    sandbox("outer", Some("off")),
                    sandbox("inner", Some("host")),
                ],
                "not sent: sandbox \"outer\" has network off",
            ),
            (
                vec![sandbox("jail", None)],
                "not sent: sandbox \"jail\" has network off",
            ),
        ] {
            let (listener, url) = untouched();
            let err = client().send(&get(&url), &SandboxStack(stack)).unwrap_err();
            assert_eq!(err.to_string(), refusal);
            assert_untouched(&listener);
        }
        for stack in [
            vec![sandbox("wide", Some("host"))],
            vec![sandbox("wide", Some("host")), sandbox("files", None)],
            vec![],
        ] {
            let (base, server) = serve(vec![answer("200 OK", &[], b"pong")]);
            let response = client().send(&get(&base), &SandboxStack(stack)).unwrap();
            assert_eq!((response.status, response.body.as_str()), (200, "pong"));
            assert_eq!(server.join().unwrap().len(), 1);
        }
    }

    #[test]
    fn zero_timeout_inside_an_offline_sandbox_reports_the_sandbox() {
        let (listener, url) = untouched();
        let mut sent = get(&url);
        sent.timeout = Duration::ZERO;
        let offline = SandboxStack(vec![sandbox("offline", Some("off"))]);
        assert_eq!(
            client().send(&sent, &offline),
            Err(HttpError::Confined {
                sandbox: Some("offline".into()),
                network: "off",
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
