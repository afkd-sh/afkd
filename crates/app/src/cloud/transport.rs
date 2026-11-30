//! The link's transport: a WebSocket over TCP, with TLS for a `wss://` URL, opened by the
//! daemon itself, so a machine behind NAT needs no open port. [`Connect`] and [`Session`] are
//! the seam the link's loop is tested through; [`Tungstenite`] is the real one.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::sync::Arc;
use std::time::Duration;

use afkd_wire::cloud::{READS_HEADER, READ_NAMES, REFUSED_CLOSE};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::handshake::HandshakeError;
use tungstenite::http::header::AUTHORIZATION;
use tungstenite::http::{HeaderName, HeaderValue, StatusCode};
use tungstenite::{Message, WebSocket};

/// How long an open waits for the server's TCP connect, and then for each read of its
/// handshake.
const OPEN_BOUND: Duration = Duration::from_secs(10);

/// How long a read of an open link waits before it answers [`Received::Quiet`], so its loop
/// sees a stop within about this long.
pub(crate) const READ_TICK: Duration = Duration::from_secs(1);

/// What one read of an open link brought.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Received {
    /// A text frame as the server sent it: an assignment, a call, or a frame the link passes over.
    Frame(String),
    /// A ping or a pong: the server is there and has nothing new.
    Alive,
    /// Nothing within [`READ_TICK`].
    Quiet,
}

/// Why a link could not be opened.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OpenFault {
    /// The server refused the credential.
    Refused,
    /// The server could not be reached, or its answer was not a link; the reason says which.
    Unreachable(String),
}

/// Why an open link ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LinkFault {
    /// The server closed the link because the credential no longer names a machine.
    Refused,
    /// The server closed the link; the reason is its own, or says it gave none.
    Closed(String),
    /// The link broke under the machine: a reset, a protocol fault, a frame that does not parse.
    Broken(String),
}

/// Opens links. Shared by the link's thread, so a test scripts what each open gives.
pub(crate) trait Connect: Send + Sync {
    /// Opens the link at `url`, presenting `credential` as its bearer token.
    ///
    /// # Errors
    ///
    /// Returns [`OpenFault::Refused`] when the server refuses the credential, and
    /// [`OpenFault::Unreachable`] when there is no link to open.
    fn open(&self, url: &str, credential: &str) -> Result<Box<dyn Session>, OpenFault>;
}

/// One open link, read by the link's thread alone.
pub(crate) trait Session: Send {
    /// The next thing the server sent, or [`Received::Quiet`] after [`READ_TICK`] of silence.
    ///
    /// # Errors
    ///
    /// Returns the [`LinkFault`] that ended the link.
    fn next(&mut self) -> Result<Received, LinkFault>;

    /// Sends `text` to the server as one text frame.
    ///
    /// # Errors
    ///
    /// Returns [`LinkFault::Broken`] when the frame could not be written.
    fn send(&mut self, text: &str) -> Result<(), LinkFault>;
}

/// The real [`Connect`]: a `tungstenite` WebSocket over a `TcpStream`, inside rustls for a
/// `wss://` URL, trusting the roots it was built with.
pub(crate) struct Tungstenite {
    tls: Arc<ClientConfig>,
}

impl std::fmt::Debug for Tungstenite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tungstenite").finish_non_exhaustive()
    }
}

impl Tungstenite {
    /// A connector that trusts `roots` alone, on the ring provider.
    ///
    /// # Errors
    ///
    /// Returns the [`rustls::Error`] of a provider that supports none of the default TLS
    /// versions, which the ring provider does not.
    pub(crate) fn new(roots: RootCertStore) -> Result<Self, rustls::Error> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self { tls: Arc::new(tls) })
    }

    /// The connector the daemon uses: the webpki roots, as a browser trusts.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub(crate) fn webpki() -> Result<Self, rustls::Error> {
        Self::new(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
    }
}

impl Connect for Tungstenite {
    fn open(&self, url: &str, credential: &str) -> Result<Box<dyn Session>, OpenFault> {
        let unreachable = |why: String| OpenFault::Unreachable(why);
        let mut request = url
            .into_client_request()
            .map_err(|err| unreachable(format!("{url} is no link address: {err}")))?;
        let bearer = HeaderValue::from_str(&format!("Bearer {credential}"))
            .map_err(|_| unreachable("the credential is not a header value".to_owned()))?;
        request.headers_mut().insert(AUTHORIZATION, bearer);
        // Name the frames and assignment keys this daemon reads, so the server sends it no other.
        let reads = HeaderValue::from_str(&READ_NAMES.join(", ")).map_err(|_| {
            unreachable("the frames and keys read are not a header value".to_owned())
        })?;
        request
            .headers_mut()
            .insert(HeaderName::from_static(READS_HEADER), reads);
        let uri = request.uri().clone();
        let secure = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") => false,
            _ => return Err(unreachable(format!("{url} is no ws:// or wss:// address"))),
        };
        let host = uri
            .host()
            .map(|host| {
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_owned()
            })
            .ok_or_else(|| unreachable(format!("{url} names no host")))?;
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let tcp = connect_bounded(&host, port)
            .map_err(|err| unreachable(format!("cannot connect to {host}:{port}: {err}")))?;
        // Bound each handshake read, so a server that accepts and says nothing frees the open.
        tcp.set_read_timeout(Some(OPEN_BOUND))
            .and_then(|()| tcp.set_write_timeout(Some(OPEN_BOUND)))
            .map_err(|err| unreachable(err.to_string()))?;
        let stream = if secure {
            let name = ServerName::try_from(host.clone())
                .map_err(|err| unreachable(format!("{host} is no TLS server name: {err}")))?;
            let connection = ClientConnection::new(Arc::clone(&self.tls), name)
                .map_err(|err| unreachable(format!("TLS: {err}")))?;
            Stream::Tls(Box::new(StreamOwned::new(connection, tcp)))
        } else {
            Stream::Plain(tcp)
        };
        let (socket, _) = tungstenite::client(request, stream).map_err(|err| match err {
            HandshakeError::Failure(tungstenite::Error::Http(response))
                if response.status() == StatusCode::UNAUTHORIZED =>
            {
                OpenFault::Refused
            }
            HandshakeError::Failure(err) => unreachable(err.to_string()),
            HandshakeError::Interrupted(_) => {
                unreachable("the server did not answer the handshake".to_owned())
            }
        })?;
        socket
            .get_ref()
            .tcp()
            .set_read_timeout(Some(READ_TICK))
            .map_err(|err| unreachable(err.to_string()))?;
        Ok(Box::new(Open { socket }))
    }
}

/// Connects to the first of `host`'s addresses that answers within [`OPEN_BOUND`].
fn connect_bounded(host: &str, port: u16) -> io::Result<TcpStream> {
    let addresses: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the name has no address");
    for address in addresses {
        match TcpStream::connect_timeout(&address, OPEN_BOUND) {
            Ok(tcp) => return Ok(tcp),
            Err(err) => last = err,
        }
    }
    Err(last)
}

/// The byte stream a link runs over: plain TCP for `ws://`, TLS over TCP for `wss://`.
enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    /// The TCP stream underneath, whose timeouts bound every read.
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => tls.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

/// An open [`Tungstenite`] link.
struct Open {
    socket: WebSocket<Stream>,
}

impl Session for Open {
    fn next(&mut self) -> Result<Received, LinkFault> {
        match self.socket.read() {
            Ok(Message::Text(text)) => Ok(Received::Frame(text.as_str().to_owned())),
            // A ping's pong is queued by the read and written by the next one.
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => {
                Ok(Received::Alive)
            }
            Ok(Message::Close(frame)) => Err(match frame {
                Some(frame) if u16::from(frame.code) == REFUSED_CLOSE => LinkFault::Refused,
                Some(frame) if !frame.reason.is_empty() => {
                    LinkFault::Closed(format!("the server closed the link: {}", frame.reason))
                }
                _ => LinkFault::Closed("the server closed the link".to_owned()),
            }),
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(Received::Quiet)
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                Err(LinkFault::Closed("the server closed the link".to_owned()))
            }
            Err(err) => Err(LinkFault::Broken(err.to_string())),
        }
    }

    fn send(&mut self, text: &str) -> Result<(), LinkFault> {
        self.socket
            .send(Message::text(text))
            .map_err(|err| LinkFault::Broken(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection};
    use tungstenite::handshake::server::{ErrorResponse, Request, Response};

    use super::*;

    /// The loopback server's certificate, for `127.0.0.1` and `localhost`, and its key.
    const CERT: &[u8] = include_bytes!("../../tests/fixtures/link-tls/cert.der");
    const KEY: &[u8] = include_bytes!("../../tests/fixtures/link-tls/key.der");

    /// The link frame as the server knows it.
    const FRAME: &str = r#"{"configurations":{"develop":{"files":{"daemon.afk":"import \"jobs\"\n// 監視 — the configuration\n","jobs/jobs.afk":"// ジョブ\n"},"machine":"orbit","machines":["orbit"],"elsewhere":[]}}}"#;

    /// A loopback `wss://` server that takes `links` connections: each completes TLS and the
    /// WebSocket handshake, reports its `Authorization` header and then its [`READS_HEADER`] as
    /// `afkd-reads: <value>`, waits `quiet`, then sends [`FRAME`] and holds the link until the
    /// client goes, reporting each text frame the client sends after the headers. A connection
    /// whose handshake fails is passed over.
    fn serve(links: usize, quiet: Duration) -> (u16, mpsc::Receiver<String>) {
        let tls =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(CERT)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
                )
                .unwrap();
        let tls = Arc::new(tls);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen) = mpsc::channel();
        thread::spawn(move || {
            for tcp in listener.incoming().take(links) {
                let tcp = tcp.unwrap();
                let stream =
                    StreamOwned::new(ServerConnection::new(Arc::clone(&tls)).unwrap(), tcp);
                let seen_tx = seen_tx.clone();
                let heard_tx = seen_tx.clone();
                #[expect(
                    clippy::result_large_err,
                    reason = "tungstenite's handshake callback answers with its own error response"
                )]
                let record = move |request: &Request, response: Response| {
                    let bearer = request
                        .headers()
                        .get(AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let _ = seen_tx.send(bearer);
                    let reads = request
                        .headers()
                        .get(READS_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    let _ = seen_tx.send(format!("{READS_HEADER}: {reads}"));
                    Ok::<_, ErrorResponse>(response)
                };
                let Ok(mut socket) = tungstenite::accept_hdr(stream, record) else {
                    continue;
                };
                thread::sleep(quiet);
                socket.send(Message::text(FRAME)).unwrap();
                while let Ok(message) = socket.read() {
                    if let Message::Text(text) = message {
                        let _ = heard_tx.send(text.as_str().to_owned());
                    }
                }
            }
        });
        (port, seen)
    }

    #[test]
    fn a_wss_link_carries_the_bearer_and_a_frame_across_quiet_ticks() {
        let (port, seen) = serve(1, Duration::from_millis(2500));
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(CERT)).unwrap();
        let connect = Tungstenite::new(roots).unwrap();
        let url = format!("wss://127.0.0.1:{port}/api/machine/link");
        let mut session = connect.open(&url, "afk_machine_test").unwrap();
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            "Bearer afk_machine_test"
        );
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            "afkd-reads: service, queue_capacity, plugin_update, unpooled",
            "the upgrade names the frames this afkd reads"
        );
        let mut quiet = 0;
        let frame = loop {
            match session.next().unwrap() {
                Received::Quiet => quiet += 1,
                Received::Alive => {}
                Received::Frame(frame) => break frame,
            }
            assert!(quiet < 10, "no frame after {quiet} quiet reads");
        };
        assert!(quiet >= 2, "the frame came after {quiet} quiet reads");
        assert_eq!(frame, FRAME);

        let report = r#"{"fault":"develop does not run: plugin `@acme/媒体` is not installed"}"#;
        session.send(report).unwrap();
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            report,
            "the report reaches the server whole"
        );
    }

    #[test]
    fn an_untrusted_certificate_is_refused_not_skipped() {
        let (port, _seen) = serve(1, Duration::ZERO);
        let connect = Tungstenite::webpki().unwrap();
        let url = format!("wss://127.0.0.1:{port}/api/machine/link");
        let Err(OpenFault::Unreachable(why)) = connect.open(&url, "afk_machine_test") else {
            panic!("a certificate no root vouches for opened a link");
        };
        assert!(why.contains("certificate"), "{why}");
    }
}
