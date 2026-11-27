//! The proxy a sandbox reaches its listed names through (ADR-0084 §5): an HTTP/1.1 proxy on
//! `127.0.0.1`, outside the sandbox, that takes `CONNECT host:port` and a plain-HTTP request
//! in absolute form. It checks the name each connection asks for against the sandbox's
//! lists, resolves it itself and dials it, so a listed name is reached only at that name.
//! A name that resolves to the loopback is refused, since only a `localhost` entry reaches
//! it, but for a `.localhost` name, which is the loopback by definition (RFC 6761).
//!
//! It serves only the connections its own supervisor made ([`crate::admit`]), so no other
//! process on the machine, another sandbox included, can use the names this one lists.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use afkd_sandbox::{is_loopback, Destination, Network};

use crate::admit::Admitted;
use crate::supervise::refusal;

/// The longest request head the proxy reads.
const HEAD_MAX: usize = 16 * 1024;

/// How long a dial to an upstream address may take.
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a turned-away client is read from before its connection closes, and at most how
/// much of it.
const LINGER: Duration = Duration::from_secs(1);
/// The most a turned-away client is read before its connection closes.
const LINGER_MAX: usize = 1 << 20;

/// How long the proxy waits for the supervisor's note of a connection it accepted.
const ADMIT_WAIT: Duration = Duration::from_secs(2);

/// How the proxy turns a name and port into addresses: the system's resolver in a sandbox,
/// a table in a test.
pub(crate) type Resolve = fn(&str, u16) -> io::Result<Vec<SocketAddr>>;

/// The system's resolver.
pub(crate) fn system_resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((name, port).to_socket_addrs()?.collect())
}

/// One sandbox's proxy.
pub(crate) struct Proxy {
    /// Its listener on `127.0.0.1`.
    listener: TcpListener,
    /// What the sandbox may reach.
    network: Network,
    /// The connections the supervisor made to it.
    admitted: Arc<Admitted>,
    /// How names become addresses.
    resolve: Resolve,
}

// A function pointer prints as an address; the rest is what a reader wants.
impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy")
            .field("listener", &self.listener)
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

impl Proxy {
    /// A proxy on `listener` for a sandbox reaching `network`, serving the connections
    /// `admitted` notes.
    pub(crate) fn new(
        listener: TcpListener,
        network: Network,
        admitted: Arc<Admitted>,
        resolve: Resolve,
    ) -> Self {
        Self {
            listener,
            network,
            admitted,
            resolve,
        }
    }

    /// What ends [`Proxy::serve`] from outside: a handle on the same listener.
    ///
    /// # Errors
    ///
    /// The error of duplicating the listener's descriptor.
    pub(crate) fn closer(&self) -> io::Result<ProxyCloser> {
        Ok(ProxyCloser {
            listener: self.listener.try_clone()?,
        })
    }

    /// Serves every connection on a thread of its own, until its [`ProxyCloser`] closes the
    /// listener, which makes `accept` fail with `EINVAL`; any other failure is that
    /// connection's, and the next one is accepted.
    pub(crate) fn serve(self) {
        let this = Arc::new(self);
        loop {
            match this.listener.accept() {
                Ok((stream, _)) => {
                    let this = Arc::clone(&this);
                    thread::spawn(move || this.answer(stream));
                }
                Err(err) if err.raw_os_error() == Some(libc::EINVAL) => return,
                Err(_) => {}
            }
        }
    }

    /// Answers one client.
    fn answer(&self, mut client: TcpStream) {
        let admitted = client
            .peer_addr()
            .is_ok_and(|peer| self.admitted.take(peer, ADMIT_WAIT));
        if !admitted {
            refusal("a connection to its proxy that it did not make");
            return turn_away(
                client,
                &status(403, "afkd's proxy serves its own jail alone"),
            );
        }
        let Some((request, early)) = read_head(&mut client)
            .ok()
            .and_then(|(head, early)| Some((Request::parse(&head)?, early)))
        else {
            return turn_away(client, &status(400, "the request head is not one"));
        };
        let Some((host, port)) = request.destination() else {
            return turn_away(client, &status(400, "the request names no host"));
        };
        let endpoint = format!("{host}:{port}");
        let destination = Destination::of(&host);
        if !self.network.allows(&destination, port) {
            let why = format!("{endpoint}, which its network list does not name");
            refusal(&why);
            return turn_away(client, &status(403, &format!("afkd: jail refused {why}")));
        }
        let upstream = match self.dial(&destination, port) {
            Ok(upstream) => upstream,
            Err(why) => return turn_away(client, &status(502, &format!("{endpoint}: {why}"))),
        };
        let opened = if request.method == "CONNECT" {
            client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        } else {
            (&upstream).write_all(&request.origin_form(&host, port))
        };
        if opened.and_then(|()| (&upstream).write_all(&early)).is_ok() {
            splice(client, upstream);
        }
    }

    /// A connection to `destination` at `port`: an address as it is, a `.localhost` name on
    /// the loopback, any other name as the resolver gives it, never on the loopback.
    fn dial(&self, destination: &Destination, port: u16) -> Result<TcpStream, String> {
        let addresses = match destination {
            Destination::Address(ip) => vec![SocketAddr::new(*ip, port)],
            Destination::Name(name) if name == "localhost" || name.ends_with(".localhost") => {
                vec![
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
                ]
            }
            Destination::Name(name) => {
                let all =
                    (self.resolve)(name, port).map_err(|err| format!("not resolved: {err}"))?;
                let away: Vec<SocketAddr> = all
                    .iter()
                    .copied()
                    .filter(|at| !is_loopback(at.ip()))
                    .collect();
                if away.is_empty() && !all.is_empty() {
                    let why = format!(
                        "{name}:{port}, which resolves to the loopback that only a localhost \
                         entry reaches"
                    );
                    refusal(&why);
                    return Err(why);
                }
                away
            }
        };
        let mut last = "no address".to_owned();
        for at in addresses {
            match TcpStream::connect_timeout(&at, DIAL_TIMEOUT) {
                Ok(stream) => return Ok(stream),
                Err(err) => last = err.to_string(),
            }
        }
        Err(last)
    }
}

/// Ends a served proxy: the listener it serves, shut down for reading, so its `accept` wakes
/// and fails and the serving thread returns. The connections it already took run on.
#[derive(Debug)]
pub(crate) struct ProxyCloser {
    /// A duplicate of the proxy's listener, on the same socket.
    listener: TcpListener,
}

impl ProxyCloser {
    /// Shuts the listener down, so no connection is accepted again.
    pub(crate) fn close(&self) {
        // SAFETY: `shutdown` on a live socket fd; a failure leaves it open, with nothing to do.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RD) };
    }
}

/// The request head a client sent, and the bytes it sent after it.
fn read_head(client: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let end = find(&buffer, b"\r\n\r\n").map(|end| end + 4);
        if end.unwrap_or(buffer.len()) > HEAD_MAX {
            return Err(io::Error::other("the head is too long"));
        }
        if let Some(end) = end {
            let early = buffer.split_off(end);
            return Ok((buffer, early));
        }
        let read = client.read(&mut chunk)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Where `needle` first starts in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A request head, parsed.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    /// The method, as sent.
    method: String,
    /// The request target: `host:port` for a `CONNECT`, an absolute URL for any other.
    target: String,
    /// The protocol version.
    version: String,
    /// The headers, in order.
    headers: Vec<(String, String)>,
}

impl Request {
    /// The request `head` holds, `None` when its first line is not a request line.
    fn parse(head: &[u8]) -> Option<Self> {
        let head = std::str::from_utf8(head).ok()?;
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let (method, target, version) = (first.next()?, first.next()?, first.next()?);
        if first.next().is_some() || !version.starts_with("HTTP/1.") {
            return None;
        }
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
            .collect();
        Some(Self {
            method: method.to_owned(),
            target: target.to_owned(),
            version: version.to_owned(),
            headers,
        })
    }

    /// The host and port the request goes to: a `CONNECT`'s authority, or a plain-HTTP
    /// URL's, port 80 unless it writes one.
    fn destination(&self) -> Option<(String, u16)> {
        let connect = self.method == "CONNECT";
        let authority = if connect {
            self.target.as_str()
        } else {
            let rest = self.target.strip_prefix("http://")?;
            rest.split(['/', '?', '#']).next()?
        };
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let (host, port) = match authority.strip_prefix('[') {
            Some(bracketed) => {
                let (v6, rest) = bracketed.split_once(']')?;
                (format!("[{v6}]"), rest.strip_prefix(':'))
            }
            None => match authority.rsplit_once(':') {
                Some((host, port)) => (host.to_owned(), Some(port)),
                None => (authority.to_owned(), None),
            },
        };
        let port = match port {
            Some(port) => port.parse().ok()?,
            None if !connect => 80,
            None => return None,
        };
        (!host.is_empty()).then_some((host, port))
    }

    /// The request as an origin server takes it: its path, a `Host` that is the checked
    /// URL's own, so a shared front cannot be asked for another host, its other headers
    /// without the proxy's own, and `Connection: close`, so a second request on the connection
    /// goes through the proxy's check again.
    fn origin_form(&self, host: &str, port: u16) -> Vec<u8> {
        let rest = self.target.strip_prefix("http://").unwrap_or(&self.target);
        let path = rest.find('/').map_or("/", |start| &rest[start..]);
        let mut out = format!(
            "{} {path} {}\r\nHost: {host}:{port}\r\n",
            self.method, self.version
        );
        for (name, value) in &self.headers {
            let hop = [
                "host",
                "proxy-authorization",
                "proxy-connection",
                "connection",
                "keep-alive",
            ]
            .iter()
            .any(|own| name.eq_ignore_ascii_case(own));
            if !hop {
                let _ = write!(out, "{name}: {value}\r\n");
            }
        }
        out.push_str("Connection: close\r\n\r\n");
        out.into_bytes()
    }
}

/// Answers `client` with `response` and closes: writes it, ends the writing half, and reads
/// what the client still sends for a moment, so the close does not reset the connection
/// under the answer before the client has read it.
fn turn_away(mut client: TcpStream, response: &[u8]) {
    let _ = client.write_all(response);
    let _ = client.shutdown(Shutdown::Write);
    let _ = client.set_read_timeout(Some(LINGER));
    let mut sink = [0u8; 4096];
    let mut drained = 0;
    while drained < LINGER_MAX {
        match client.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(read) => drained += read,
        }
    }
}

/// A whole response of `code` whose body is `why`, which closes its connection.
fn status(code: u16, why: &str) -> Vec<u8> {
    let reason = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Bad Gateway",
    };
    let body = format!("{why}\n");
    format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Moves bytes both ways between `a` and `b` until both sides are done.
fn splice(a: TcpStream, b: TcpStream) {
    let (Ok(a2), Ok(b2)) = (a.try_clone(), b.try_clone()) else {
        return;
    };
    let one_way = thread::spawn(move || pipe(a2, b2));
    pipe(b, a);
    let _ = one_way.join();
}

/// Copies `from` to `to` until `from` ends, then ends `to`'s writing half.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let _ = io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_sandbox::parse_network_entry;

    fn network(entries: &[&str]) -> Network {
        Network::of(vec![entries
            .iter()
            .map(|e| parse_network_entry(e).unwrap())
            .collect()])
    }

    /// `rebind.example` resolves to the loopback, and no other name to anything.
    fn fake_resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        match name {
            "rebind.example" => Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]),
            _ => Err(io::Error::other("no such name")),
        }
    }

    /// A proxy for `entries` on a loopback port, served on a thread; its address, and where
    /// a test notes a connection as the supervisor does.
    fn proxy(entries: &[&str]) -> Served {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let admitted = Arc::new(Admitted::default());
        let proxy = Proxy::new(
            listener,
            network(entries),
            Arc::clone(&admitted),
            fake_resolve,
        );
        thread::spawn(move || proxy.serve());
        (at, admitted)
    }

    /// A loopback server that answers one connection with what it read, prefixed; its port.
    fn echo() -> (u16, thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = vec![0u8; 512];
            let read = stream.read(&mut buffer).unwrap();
            let seen = buffer[..read].to_vec();
            stream.write_all(b"echo:").unwrap();
            stream.write_all(&seen).unwrap();
            seen
        });
        (port, served)
    }

    /// A proxy for `entries` and the admission its tests note connections in.
    type Served = (SocketAddr, Arc<Admitted>);

    /// Sends `head` to the proxy `at` from a connection its supervisor made, then `after`,
    /// and reads everything back.
    fn admitted_exchange(at: &Served, head: &str, after: &[u8]) -> String {
        let stream = TcpStream::connect(at.0).unwrap();
        at.1.note(stream.local_addr().unwrap());
        talk(stream, head, after)
    }

    /// Writes `head` and `after` on `stream`, ends its writing half, and reads the answer.
    fn talk(mut stream: TcpStream, head: &str, after: &[u8]) -> String {
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(after).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut back = String::new();
        let _ = stream.read_to_string(&mut back);
        back
    }

    fn connect(target: &str) -> String {
        format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n")
    }

    #[test]
    fn a_listed_name_is_tunnelled_and_anything_else_refused() {
        let (port, served) = echo();
        let at = proxy(&[&format!("*.localhost:{port}")]);
        let back = admitted_exchange(&at, &connect(&format!("api.localhost:{port}")), b"ping");
        assert_eq!(back, "HTTP/1.1 200 Connection established\r\n\r\necho:ping");
        assert_eq!(served.join().unwrap(), b"ping");

        for target in [
            format!("other.example:{port}"),
            format!("localhost:{port}"),
            format!("127.0.0.1:{port}"),
            format!("api.localhost:{}", port.wrapping_add(1)),
        ] {
            let back = admitted_exchange(&at, &connect(&target), b"");
            assert!(
                back.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "{target}: {back}"
            );
            assert!(
                back.contains("which its network list does not name"),
                "{target}: {back}"
            );
        }
    }

    #[test]
    fn a_star_never_reaches_the_loopback_by_a_localhost_name() {
        let (port, _served) = echo();
        let at = proxy(&[&format!("*:{port}")]);
        for target in [format!("api.localhost:{port}"), format!("localhost:{port}")] {
            let back = admitted_exchange(&at, &connect(&target), b"");
            assert!(
                back.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "{target}: {back}"
            );
        }
    }

    #[test]
    fn a_name_that_resolves_to_the_loopback_is_refused() {
        let at = proxy(&["rebind.example:5432"]);
        let back = admitted_exchange(&at, &connect("rebind.example:5432"), b"");
        assert!(back.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{back}");
        assert!(back.contains("resolves to the loopback"), "{back}");
    }

    #[test]
    fn a_connection_the_supervisor_did_not_make_is_turned_away() {
        let at = proxy(&["*:443"]);
        let stranger = TcpStream::connect(at.0).unwrap();
        let back = talk(stranger, &connect("example.org:443"), b"");
        assert!(back.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{back}");
        assert!(back.contains("serves its own jail alone"), "{back}");
    }

    #[test]
    fn a_plain_http_request_goes_on_in_origin_form_and_closes() {
        let (port, served) = echo();
        let at = proxy(&[&format!("localhost:{port}")]);
        let back = admitted_exchange(
            &at,
            &format!(
                "GET http://localhost:{port}/v1/日本?q=1 HTTP/1.1\r\nHost: elsewhere.example\r\n\
                 Proxy-Authorization: Basic YWZrZDp0\r\nProxy-Connection: keep-alive\r\n\
                 Connection: keep-alive\r\n\r\n"
            ),
            b"",
        );
        let sent = String::from_utf8(served.join().unwrap()).unwrap();
        assert!(sent.starts_with("GET /v1/日本?q=1 HTTP/1.1\r\n"), "{sent}");
        assert!(
            sent.contains(&format!("Host: localhost:{port}\r\n")),
            "{sent}"
        );
        assert!(sent.ends_with("Connection: close\r\n\r\n"), "{sent}");
        for gone in [
            "Proxy-Authorization",
            "Proxy-Connection",
            "keep-alive",
            "elsewhere",
        ] {
            assert!(!sent.contains(gone), "{gone}: {sent}");
        }
        assert!(back.starts_with("echo:GET /v1/"), "{back}");
    }

    #[test]
    fn a_closed_proxy_stops_serving() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = Proxy::new(
            listener,
            network(&["*:443"]),
            Arc::new(Admitted::default()),
            fake_resolve,
        );
        let closer = proxy.closer().unwrap();
        let served = thread::spawn(move || proxy.serve());
        thread::sleep(Duration::from_millis(100));
        closer.close();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !served.is_finished() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(served.is_finished(), "the serving thread did not return");
        served.join().unwrap();
    }

    #[test]
    fn a_head_past_the_limit_is_refused() {
        let at = proxy(&["*:443"]);
        let long = format!(
            "CONNECT example.org:443 HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(HEAD_MAX + 10)
        );
        let back = admitted_exchange(&at, &long, b"");
        assert!(back.starts_with("HTTP/1.1 400 "), "{back}");
    }

    #[test]
    fn a_request_names_its_destination() {
        let parse = |head: &str| Request::parse(head.as_bytes()).unwrap().destination();
        assert_eq!(
            parse("CONNECT github.com:22 HTTP/1.1\r\n"),
            Some(("github.com".into(), 22))
        );
        assert_eq!(
            parse("CONNECT [2001:db8::1]:443 HTTP/1.1\r\n"),
            Some(("[2001:db8::1]".into(), 443))
        );
        assert_eq!(parse("CONNECT github.com HTTP/1.1\r\n"), None);
        assert_eq!(parse("CONNECT :443 HTTP/1.1\r\n"), None);
        assert_eq!(
            parse("GET http://a.example/x HTTP/1.1\r\n"),
            Some(("a.example".into(), 80))
        );
        assert_eq!(
            parse("GET http://u:p@a.example:8080 HTTP/1.1\r\n"),
            Some(("a.example".into(), 8080))
        );
        assert_eq!(parse("GET /relative HTTP/1.1\r\n"), None);
        assert!(Request::parse(b"nonsense\r\n").is_none());
    }
}
