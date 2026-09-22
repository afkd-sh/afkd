//! End-to-end tests for the **shipped `@afkd/web-top` companion** — the relay that puts
//! the daemon's control wire in front of a browser.
//!
//! `e2e_webui_example.rs` covers the one companion that folds the wire into a model; this
//! is the opposite shape and the reason it has its own suite: web-top folds **nothing**.
//! Every subscriber opens its own attach, every frame that attach reads is forwarded
//! verbatim, and the commands a page posts are keyed back to that subscriber's own socket.
//! So the claims here are about *per-subscriber* behaviour — two snapshots rather than one
//! shared ring, a ceiling that is really a ceiling, a fire that fans to both tabs — which
//! no single-client suite can make.
//!
//! The relay is python3, so every python-driven leg **gates on `python3`** and skips loudly
//! without it ([`python3_available`], the `e2e_companion` idiom).
//!
//! Two shapes of daemon appear, deliberately:
//!
//! - The **real** one, for everything an operator can see: the install, the page, the
//!   streams, the fires they drive and the drain.
//! - A **stub** ([`Stub`]) — a `UnixListener` in a temp dir with the relay spawned as the
//!   test's own child — for the three things a correct daemon cannot show. A conforming
//!   daemon never rejects a correct hello, never writes a line past the wire's own 64 KiB
//!   cap, and never starts a companion whose settings it would have refused at `validate`.
//!   Being the parent is the only honest oracle for all three.
//!
//! Every blocking read is bounded by a deadline or a socket timeout: a frame that never
//! arrives must **fail**, not hang. No network anywhere — the only sockets are the daemon's
//! own and a loopback listener the relay binds.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use tempfile::TempDir;

// --- the shipped tree --------------------------------------------------------------

/// The relay's name, as the manifest spells it and every verb reads it back.
const NAME: &str = "@afkd/web-top";

/// The relay's root — the directory `afkd install` takes, reached from this crate the way
/// the doc manuals are. Canonicalized, because the install report echoes the resolved path
/// and the test compares against it.
fn plugin_root() -> PathBuf {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/@afkd/web-top");
    std::fs::canonicalize(root).expect("the shipped relay resolves")
}

/// The version the shipped manifest declares — **parsed**, so a version bump moves the
/// plugin and not this file.
fn manifest_version() -> String {
    let manifest =
        std::fs::read_to_string(plugin_root().join("afkd-plugin.toml")).expect("the manifest");
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = "))
        .map(|value| value.trim().trim_matches('"').to_string())
        .expect("the manifest declares a version")
}

// --- the fixtures ------------------------------------------------------------------

/// Two services the relay has to carry.
///
/// The fired one is **namespaced and wide-glyph on purpose**: its name has to survive the
/// snapshot frame, a `POST /command` body, the frame the relay composes from it and the
/// daemon's own `[name]`-prefixed log lines — and its `group` is a prefix of its own
/// qualified name. `never` is the negative control nothing ever fires, so a command that
/// must not reach the wire has a file on disk to be absent.
const SERVICES: &str = r#"service ops::監視 {
  description "ウェブ — the wide one"
  trigger none
  run {
    run_cmd "touch fired.txt"
    run_cmd "echo ライン one"
  }
}

service never {
  trigger none
  run { run_cmd "touch never.txt" }
}
"#;

/// The fired service's fully-qualified name, as the wire carries it.
const BUSY: &str = "ops::監視";

/// `SERVICES` plus a `plugin` block naming the shipped relay.
fn config_with_block(body: &str) -> String {
    format!("{SERVICES}\nplugin {NAME} {{\n{body}}}\n")
}

/// Install the shipped relay into `home` through the real verb.
fn install_relay(home: &Path) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(home, &["install", &plugin_root().display().to_string()]);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// A free loopback port, taken by binding an ephemeral one and closing it — the
/// `e2e_control.rs` idiom. Used only where the **same** address must be served twice.
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

// --- budgets ------------------------------------------------------------------------

/// How long a daemon-log line, a page reply or a child's exit may take. Generous, because
/// it bounds a failure rather than timing a success.
const BUDGET: Duration = Duration::from_secs(20);

/// The per-read timeout on every socket this file opens, so a peer that goes quiet fails
/// the leg at its own deadline instead of wedging the test binary.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

// --- the daemon ----------------------------------------------------------------------

/// Poll the daemon log until it holds `needle`, up to `budget`, returning what it holds.
fn wait_for_daemon_log(home: &Path, needle: &str, budget: Duration) -> String {
    let deadline = Instant::now() + budget;
    loop {
        let log = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        if log.contains(needle) || Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The port the relay's own serving line announced, off whatever pumped it.
fn serving_port(text: &str) -> Option<u16> {
    text.rsplit_once("serving http://")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.rsplit_once(':'))
        .map(|(_, digits)| {
            digits
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|digits| digits.parse().ok())
}

/// Start a headless daemon over `config` with the relay installed, and wait for the page it
/// serves. Returns the daemon, its `$HOME`, and the port the relay bound.
fn daemon_serving(config: &str) -> (StreamingDaemon, TempDir, u16) {
    let dir = dir_with_config(config);
    let (out, err, code) = install_relay(dir.path());
    assert_eq!(code, Some(0), "installing the shipped relay: {out}{err}");
    let daemon = spawn_headless_streaming(dir.path(), &[]);
    let port = relay_port(dir.path());
    (daemon, dir, port)
}

/// The port the relay announced into `home`'s daemon log, or a panic quoting the log.
fn relay_port(home: &Path) -> u16 {
    let log = wait_for_daemon_log(home, "serving http://", BUDGET);
    serving_port(&log).unwrap_or_else(|| panic!("the relay never announced a port:\n{log}"))
}

// --- a minimal HTTP client -----------------------------------------------------------

/// One HTTP/1.1 exchange against the relay: send `request`, read to EOF, and split the
/// reply into its status code, its headers and its body. `Connection: close` on the way out
/// is what makes "read to EOF" the whole answer.
fn http(port: u16, request: &str) -> (u16, String, String) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("the relay's listener accepts a connection");
    stream.set_read_timeout(Some(BUDGET)).expect("read timeout");
    stream
        .write_all(request.as_bytes())
        .expect("write the request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the whole reply");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("the reply has no header/body split:\n{text}"));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("the reply has no status code:\n{head}"));
    (status, head.to_string(), body.to_string())
}

fn get(port: u16, path: &str) -> (u16, String, String) {
    http(
        port,
        &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
    )
}

/// `POST /command` with `body` — the exact shape the page's own client sends.
fn post_command(port: u16, body: &serde_json::Value) -> (u16, String) {
    let body = body.to_string();
    let (status, _, reply) = http(
        port,
        &format!(
            "POST /command HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    (status, reply)
}

// --- the event stream ---------------------------------------------------------------

/// `GET /stream`, held open on a socket with a read deadline.
///
/// The relay's own signals are **named** events (`stream`, `welcome`, `refused`, `closed`,
/// `bye`, `error`) and every unnamed one is a verbatim control-wire frame, so this reader
/// keeps the distinction rather than flattening it — the difference is the whole contract.
struct Sse {
    reader: BufReader<TcpStream>,
    status: u16,
}

impl Sse {
    /// Open the stream and consume its status line and headers.
    fn open(port: u16) -> (Sse, Vec<String>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the stream");
        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .expect("read timeout");
        stream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .expect("write the request");
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .expect("read the status line");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("GET /stream has no status code: {status_line}"));
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).expect("read a header line");
            if read == 0 || line.trim().is_empty() {
                break;
            }
            headers.push(line.trim().to_string());
        }
        (Sse { reader, status }, headers)
    }

    /// Open the stream and assert it was admitted.
    fn admitted(port: u16) -> Sse {
        let (sse, headers) = Sse::open(port);
        assert_eq!(sse.status, 200, "GET /stream was refused: {headers:?}");
        assert!(
            headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case("Content-Type: text/event-stream")),
            "an event stream says so in its headers: {headers:?}"
        );
        sse
    }

    /// The next line, or `None` once `deadline` passes or the stream ends.
    fn line(&mut self, deadline: Instant) -> Option<String> {
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => return Some(line.trim_end().to_string()),
                // A quiet stream is not a dead one: the read timeout is short so the
                // deadline, not the socket, decides when this leg gives up.
                Err(_) if Instant::now() < deadline => continue,
                Err(_) => return None,
            }
        }
    }

    /// The next `(event, payload)` pair: `None` for the unnamed events that carry a
    /// verbatim wire frame, `Some(name)` for the relay's own. Keepalive comments are
    /// skipped — they are the absence of news, not news.
    fn next(&mut self, budget: Duration) -> Option<(Option<String>, String)> {
        let deadline = Instant::now() + budget;
        let mut named = None;
        while let Some(line) = self.line(deadline) {
            if let Some(name) = line.strip_prefix("event: ") {
                named = Some(name.to_string());
            } else if let Some(payload) = line.strip_prefix("data: ") {
                return Some((named, payload.to_string()));
            }
        }
        None
    }

    /// The next named event and its payload, or a panic naming what did arrive.
    fn named(&mut self, budget: Duration) -> (String, serde_json::Value) {
        match self.next(budget) {
            Some((Some(name), payload)) => (
                name,
                serde_json::from_str(&payload)
                    .unwrap_or_else(|e| panic!("an event payload is not JSON ({e}): {payload}")),
            ),
            Some((None, payload)) => panic!("expected a named event, got a wire frame: {payload}"),
            None => panic!("no event arrived inside {budget:?}"),
        }
    }

    /// The next verbatim wire frame, decoded — named events in between are skipped.
    fn frame(&mut self, budget: Duration) -> serde_json::Value {
        let deadline = Instant::now() + budget;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            match self.next(Duration::from_millis(500)) {
                Some((None, payload)) => {
                    return serde_json::from_str(&payload).unwrap_or_else(|e| {
                        panic!("a forwarded frame is not JSON ({e}): {payload}")
                    });
                }
                Some((Some(name), payload)) => seen.push(format!("{name}: {payload}")),
                None => continue,
            }
        }
        panic!("no wire frame arrived inside {budget:?}; the stream said {seen:?}");
    }

    /// Frames until `pred` holds over one, or a panic naming what did arrive.
    fn frame_matching(
        &mut self,
        budget: Duration,
        pred: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + budget;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            let frame = self.frame(deadline.saturating_duration_since(Instant::now()));
            if pred(&frame) {
                return frame;
            }
            seen.push(frame);
        }
        panic!("no matching frame inside {budget:?}; the stream carried {seen:#?}");
    }

    /// This subscriber's handshake: its id, and the welcome. The two things every stream
    /// opens with, in the order the relay fixes.
    fn handshake(&mut self) -> String {
        let (event, payload) = self.named(BUDGET);
        assert_eq!(event, "stream", "a stream opens with its own id: {payload}");
        let id = payload["id"]
            .as_str()
            .unwrap_or_else(|| panic!("the stream id is not a string: {payload}"))
            .to_string();
        assert_eq!(
            id.len(),
            16,
            "the id is 16 hex characters, not something a tab next door could count to: {id}"
        );
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "the id is hex: {id}"
        );
        // The ring bound the page's fold needs before the first frame lands, settled from
        // `log_lines` — so a page never has to guess how far back it may scroll.
        assert!(
            payload["log_lines"].as_u64().is_some_and(|n| n > 0),
            "the id comes with the fold's ring bound: {payload}"
        );
        let (event, welcome) = self.named(BUDGET);
        assert_eq!(
            event, "welcome",
            "…then the daemon's own welcome: {welcome}"
        );
        assert_eq!(
            welcome["afkd"], "welcome",
            "the welcome crosses verbatim: {welcome}"
        );
        id
    }

    /// Whether the stream ends inside `budget`, taking any final event on the way.
    fn ends_within(&mut self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if self.line(deadline).is_none() {
                return true;
            }
        }
        false
    }
}

/// `GET /stream` expecting a **refusal**: the status, and the sentence that came with it.
///
/// Bounded by its own deadline rather than by EOF, because an admitted stream never ends:
/// a ceiling that stopped refusing has to **fail** this leg on the status, not hang it on
/// a body that keeps arriving.
fn refused_stream(port: u16) -> (u16, String) {
    let (mut sse, _) = Sse::open(port);
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut body = String::new();
    while Instant::now() < deadline {
        match sse.line(deadline) {
            Some(line) => {
                body.push_str(&line);
                body.push('\n');
            }
            None => break,
        }
    }
    (sse.status, body)
}

// --- the stub daemon ------------------------------------------------------------------

/// The relay spawned as the **test's own child**, against a hand-built daemon.
///
/// It carries a `Drop` that ends and reaps the child, so a failed assertion cannot leak a
/// process still holding a port.
struct Stub {
    dir: TempDir,
    listener: UnixListener,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Receiver<String>,
}

impl Stub {
    /// Bind a socket, spawn the relay against it, and send it `hello(socket)` — which is a
    /// closure so a leg can hand it a malformed line or an impossible setting.
    fn spawn(hello: impl FnOnce(&Path) -> String) -> Stub {
        let dir = TempDir::new().expect("tempdir");
        let socket = dir.path().join("sock");
        let listener = UnixListener::bind(&socket).expect("bind the stub's control socket");
        listener
            .set_nonblocking(true)
            .expect("a bounded accept, never a blocking one");

        let stderr = std::fs::File::create(dir.path().join("stderr.log")).expect("stderr log");
        let mut cmd = Command::new(python3_path());
        clear_layout_env(&mut cmd)
            .arg(plugin_root().join("web-top"))
            .current_dir(plugin_root())
            .env("HOME", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr));
        let mut child = cmd.spawn().expect("spawn the shipped relay");

        // stdout is pumped into a channel, so every read of it is bounded by a recv
        // timeout rather than by the child's willingness to speak.
        let out = child.stdout.take().expect("piped stdout");
        let (tx, stdout) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { return };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });

        let mut stub = Stub {
            stdin: child.stdin.take(),
            child: Some(child),
            stdout,
            listener,
            dir,
        };
        let line = hello(&socket);
        stub.write_stdin(&line);
        stub
    }

    /// The ordinary `hello`: proto 1, this plugin's name, the stub's socket, `settings`.
    fn spawn_with(settings: serde_json::Value) -> Stub {
        Stub::spawn(|socket| {
            serde_json::json!({
                "call": "hello",
                "proto": 1,
                "name": NAME,
                "socket": socket,
                "settings": settings,
            })
            .to_string()
        })
    }

    fn write_stdin(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("the child's stdin is open");
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .expect("write to the child's stdin");
        stdin.flush().expect("flush the child's stdin");
    }

    /// The next line the child wrote to stdout, or `None` at its deadline — a child that
    /// went quiet **and** one that died both read as "nothing came".
    fn stdout_line(&self, budget: Duration) -> Option<String> {
        self.stdout.recv_timeout(budget).ok()
    }

    /// Read and check the `hello` reply, which is the only protocol the pipe carries.
    fn expect_hello_reply(&self) {
        let line = self
            .stdout_line(BUDGET)
            .unwrap_or_else(|| panic!("the relay never answered the `hello`:\n{}", self.stderr()));
        let reply: serde_json::Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("the reply is not JSON ({e}): {line}"));
        assert_eq!(
            reply,
            serde_json::json!({"ok": true, "proto": 1}),
            "the `hello` reply is the one the protocol fixes"
        );
    }

    /// The port the relay announced on its serving line.
    fn serving_port(&self) -> u16 {
        let line = self
            .stdout_line(BUDGET)
            .unwrap_or_else(|| panic!("the relay never announced a port:\n{}", self.stderr()));
        serving_port(&line).unwrap_or_else(|| panic!("no port on the serving line: {line}"))
    }

    /// Accept one attach, bounded, and answer its `hello` with `reply`.
    fn handshake(&self, reply: serde_json::Value) -> Wire {
        let deadline = Instant::now() + BUDGET;
        let mut wire = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break Wire::new(stream),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("the relay never attached ({e}):\n{}", self.stderr()),
            }
        };
        let hello = wire.recv();
        assert_eq!(
            hello,
            serde_json::json!({"afkd": "hello", "proto": 1}),
            "every subscriber's attach opens with the handshake the wire fixes"
        );
        wire.send(&reply);
        wire
    }

    /// Everything the child has written to stderr so far.
    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("stderr.log")).unwrap_or_default()
    }

    /// The child's exit code, or a panic if it outlives `budget` — a hang must fail.
    fn exit_code(&mut self, budget: Duration) -> i32 {
        let child = self.child.as_mut().expect("the child is not reaped yet");
        let deadline = Instant::now() + budget;
        loop {
            match child.try_wait().expect("wait on the child") {
                Some(status) => {
                    self.child.take();
                    return status.code().unwrap_or_else(|| {
                        panic!("the relay was signalled, not exited:\n{}", self.stderr())
                    });
                }
                None if Instant::now() >= deadline => {
                    panic!(
                        "the relay is still running after {budget:?}:\n{}",
                        self.stderr()
                    )
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The stub's side of one attach: one reader, one writer, both bounded.
struct Wire {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Wire {
    fn new(stream: UnixStream) -> Wire {
        stream
            .set_read_timeout(Some(BUDGET))
            .expect("a bounded read on the stub's wire");
        let writer = stream.try_clone().expect("clone the stub's wire");
        Wire {
            reader: BufReader::new(stream),
            writer,
        }
    }

    fn recv(&mut self) -> serde_json::Value {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).expect("read a frame");
        assert!(read > 0, "the relay closed the wire mid-conversation");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("a frame is not JSON ({e}): {line}"))
    }

    fn send(&mut self, frame: &serde_json::Value) {
        self.send_raw(&frame.to_string());
    }

    fn send_raw(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .expect("write a frame");
        self.writer.flush().expect("flush the wire");
    }
}

// --- the legs --------------------------------------------------------------------------

#[test]
fn the_verbs_accept_the_shipped_manifest() {
    // The manifest, in both directions. `install` places the tree, `plugins` reads it
    // back, `validate` takes a block naming every declared setting and refuses one it does
    // not declare, and
    // `doctor` is the surface that sees the plugin: silent and **green** while the manifest
    // is sound, and the thing that names the file the moment it is not.
    //
    // A companion declares no host requirements — `plugins.rs` says so where it builds the
    // kind ("`[config]` has no `requires` twin, so `doctor` does not probe a companion's
    // tools") — so a green `doctor` has no companion row. Ungated on python: installing runs
    // nothing, which is the same claim as "no toolchain on the host".
    let dir = dir_with_config(SERVICES);
    let (out, err, code) = install_relay(dir.path());
    assert_eq!(code, Some(0), "{out}{err}");

    let version = manifest_version();
    assert!(
        out.contains(&format!("Installed {NAME} {version} (companion)")),
        "the report names the scoped spelling, the version and the shape: {out}"
    );

    let listed = run_subcommand_args(dir.path(), &["plugins"]);
    let listing = String::from_utf8_lossy(&listed.stdout).into_owned();
    let row = listing
        .lines()
        .find(|line| line.split_whitespace().next() == Some(NAME))
        .unwrap_or_else(|| panic!("`afkd plugins` never listed {NAME}:\n{listing}"));
    let cells: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(
        cells.get(1).copied(),
        Some(version.as_str()),
        "the listing reads the manifest's version back: {row}"
    );
    assert_eq!(
        cells.get(2).copied(),
        Some("companion"),
        "…under the shape the daemon runs: {row}"
    );

    // The tree is placed whole, two levels down, with the program still executable — and
    // there is no build step, so what is placed is what runs.
    let placed = plugins_root(dir.path()).join("@afkd").join("web-top");
    for leaf in [
        "afkd-plugin.toml",
        "README.md",
        "index.html",
        "top.mjs",
        // The fold, the keymap, the layout, the session, the key seam, the painter, the
        // stylesheet, the recorded captures and the golden screens all travel with the
        // plugin: a shipped file nothing asserts is installed can silently stop shipping,
        // and a page whose `import` lands on a 404 is a blank screen.
        "fold.mjs",
        "keymap.mjs",
        "layout.mjs",
        "session.mjs",
        "input.mjs",
        "paint.mjs",
        "dashboard.css",
        "fixtures/snapshot.jsonl",
        "goldens/overview-100x30.txt",
    ] {
        assert!(placed.join(leaf).is_file(), "the install placed {leaf}");
    }
    let exec = placed.join("web-top");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&exec)
        .expect("stat the program")
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o111,
        0o111,
        "the executable bit survives the install"
    );

    // Every declared setting validates, and a key the manifest does not declare does not.
    let full = config_with_block(
        "  port 8771\n  bind \"127.0.0.1\"\n  max_clients 4\n  runs_dir \"/tmp/afkd-runs\"\n  log_lines 500\n",
    );
    std::fs::write(main_conf(dir.path()), &full).expect("write the config");
    let ok = run_subcommand_args(dir.path(), &["validate"]);
    assert_eq!(
        ok.status.code(),
        Some(0),
        "every declared setting validates: {}{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(
        run_subcommand_args(dir.path(), &["doctor"]).status.code(),
        Some(0),
        "a sound manifest leaves `doctor` green"
    );

    std::fs::write(main_conf(dir.path()), config_with_block("  prot 8771\n"))
        .expect("write the config");
    let typo = run_subcommand_args(dir.path(), &["validate"]);
    let report =
        String::from_utf8_lossy(&typo.stdout).into_owned() + &String::from_utf8_lossy(&typo.stderr);
    assert_eq!(typo.status.code(), Some(1), "a typo'd key is a refusal");
    assert!(
        report.contains("`prot`") && report.contains("`port`"),
        "…naming the key it did not know and the one it meant: {report}"
    );

    // …and the other half of the doctor clause: skew the **placed** manifest's `proto` and
    // `doctor` is the surface that names the file. That is the whole of what `doctor` can
    // say about a companion today, and it is a positive claim rather than a shed one.
    std::fs::write(main_conf(dir.path()), &full).expect("write the config");
    let manifest = placed.join("afkd-plugin.toml");
    let skewed = std::fs::read_to_string(&manifest)
        .expect("the placed manifest")
        .replace("proto = 1", "proto = 99");
    std::fs::write(&manifest, skewed).expect("skew the placed manifest");
    let broken = run_subcommand_args(dir.path(), &["doctor"]);
    let report = String::from_utf8_lossy(&broken.stdout).into_owned()
        + &String::from_utf8_lossy(&broken.stderr);
    assert_eq!(broken.status.code(), Some(1), "a skewed manifest is a red");
    assert!(
        report.contains(&manifest.display().to_string()) && report.contains("speaks 1"),
        "…naming the manifest and both versions: {report}"
    );
}

// --- the published index ---------------------------------------------------------------

///
/// The tag is fixed on purpose: `afkd update` re-fetches the source it **recorded** at
/// install time and never re-reads the index, so a moving tag behind one address is what
/// lets an already-installed operator reach the next version at all.
const RELEASE_URL: &str =
    "https://github.com/afkd-sh/afkd-plugins/releases/download/web-top/afkd-web-top.tar.gz";

/// The name the shipped manifest declares — **parsed**, like [`manifest_version`], so the
/// index-key assertion below compares two files rather than one file and a literal.
fn manifest_name() -> String {
    let manifest =
        std::fs::read_to_string(plugin_root().join("afkd-plugin.toml")).expect("the manifest");
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("name = "))
        .map(|value| value.trim().trim_matches('"').to_string())
        .expect("the manifest declares a name")
}

/// The index this repository serves at <https://afkd.sh/plugins.json>, as bytes.
fn shipped_index() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../web/public/plugins.json");
    std::fs::read_to_string(path).expect("the shipped index")
}

/// Whether `tar` is on `PATH` — the [`python3_available`] idiom, so a `tar`-less host skips
/// loudly. afkd's own extraction is proved hermetically in `crates/app/src/fetch.rs`; `tar`
/// here only *builds* the fixture, the way the mirror's release workflow builds the real one.
fn tar_available() -> bool {
    Command::new("tar")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Copy `src` onto `dst` recursively. `std::fs::copy` carries the source's mode on Unix, so
/// `web-top`'s executable bit rides into the archive exactly as the workflow's `cp -a` does.
fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("mk dst");
    for entry in std::fs::read_dir(src).expect("read src") {
        let entry = entry.expect("a directory entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to);
        } else {
            std::fs::copy(&from, &to).expect("copy");
        }
    }
}

/// Pack the **shipped** plugin tree the way the mirror's release workflow does: one
/// top-level `afkd-web-top/` directory and nothing else, mode bits carried.
///
/// `version` rewrites the packed manifest's version line, which is how the update leg gets
/// a genuinely newer artifact at the same address without a second server.
fn pack_release(at: &Path, version: Option<&str>) -> Vec<u8> {
    let staged = at.join(format!("pack-{}", version.unwrap_or("shipped")));
    let wrapper = staged.join("afkd-web-top");
    copy_tree(&plugin_root(), &wrapper);
    if let Some(version) = version {
        let manifest = wrapper.join("afkd-plugin.toml");
        let bumped = std::fs::read_to_string(&manifest)
            .expect("the packed manifest")
            .replace(
                &format!("version = \"{}\"", manifest_version()),
                &format!("version = \"{version}\""),
            );
        std::fs::write(&manifest, bumped).expect("bump the packed manifest");
    }
    let packed = Command::new("tar")
        .current_dir(&staged)
        .args(["czf", "afkd-web-top.tar.gz", "afkd-web-top"])
        .status()
        .expect("run tar");
    assert!(packed.success(), "tar refused to pack the shipped tree");
    std::fs::read(staged.join("afkd-web-top.tar.gz")).expect("read the archive")
}

/// A loopback server that keeps answering `/<leaf>` with **whatever bytes it holds now**,
/// counting every request that reaches it.
///
/// `common::IndexServer`'s byte twin, and the reason `e2e_install.rs::serve_once` cannot
/// stand in: this suite installs and then *updates* through one address, which is two
/// fetches, and the update leg's whole claim is that the second one finds a newer artifact
/// at the **same** URL. Stopped by its own [`Drop`], so no thread outlives the test.
struct TarballServer {
    /// The URL an index entry points at.
    url: String,
    /// The port, so [`Drop`] can wake the accept.
    port: u16,
    /// The body served next — swapped by [`TarballServer::publish`].
    body: Arc<Mutex<Vec<u8>>>,
    /// Requests that reached the listener.
    hits: Arc<AtomicUsize>,
    /// Set by [`Drop`] before the wake-up connection.
    stop: Arc<AtomicBool>,
    /// The accept loop.
    server: Option<std::thread::JoinHandle<()>>,
}

impl TarballServer {
    /// Replace the artifact this address serves — the forge moving the fixed tag.
    fn publish(&self, body: Vec<u8>) {
        *self.body.lock().expect("the served body") = body;
    }

    /// How many requests have arrived so far.
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for TarballServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // `accept` blocks, so the flag alone would never be read. One connection wakes it.
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// Serve `body` as `/<leaf>` on loopback, as the forge serves a release asset.
fn serve_tarball(leaf: &str, body: Vec<u8>) -> TarballServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let body = Arc::new(Mutex::new(body));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (payload, counter, flag) = (Arc::clone(&body), Arc::clone(&hits), Arc::clone(&stop));
    let server = std::thread::spawn(move || {
        while let Ok((mut socket, _)) = listener.accept() {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            counter.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request);
            let served = payload.lock().expect("the served body").clone();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                served.len()
            );
            let _ = socket.write_all(head.as_bytes());
            let _ = socket.write_all(&served);
            let _ = socket.flush();
        }
    });
    TarballServer {
        url: format!("http://127.0.0.1:{port}/{leaf}"),
        port,
        body,
        hits,
        stop,
        server: Some(server),
    }
}

/// The index body listing the relay at `url` — the shipped file's shape with the address
/// swapped for a loopback one.
fn index_listing(url: &str) -> String {
    format!("{{\"index\": 1, \"plugins\": {{\"{NAME}\": {{\"source\": \"{url}\"}}}}}}")
}

#[test]
fn the_published_index_entry_matches_the_shipped_plugin() {
    // afkd never cross-checks an index key against the manifest it fetches, so a key that
    // drifts from the declared name installs under one spelling and lists under another —
    // a fault an operator discovers and no parse catches. Caught here instead, over the two
    // files that would drift: the index this repo deploys and the manifest it ships.
    let index: serde_json::Value =
        serde_json::from_str(&shipped_index()).expect("the shipped index is JSON");
    let plugins = index["plugins"]
        .as_object()
        .expect("the index has a `plugins` object");

    let key = plugins
        .keys()
        .find(|key| key.as_str() == NAME)
        .unwrap_or_else(|| panic!("the shipped index does not list {NAME}: {plugins:?}"));
    assert_eq!(
        key.as_str(),
        manifest_name(),
        "the index key and the manifest's declared name have drifted apart"
    );
    assert_eq!(
        plugins[NAME]["source"].as_str(),
        Some(RELEASE_URL),
        "the entry does not point at the mirror's release asset"
    );
    // The `.tar.gz` suffix is not decoration: `PluginSource::classify` routes on it, and a
    // release URL without it would be taken for a git remote and cloned.
    assert!(
        RELEASE_URL.ends_with(".tar.gz"),
        "the release URL is not classified as a tarball"
    );
}

#[test]
fn installs_by_name_through_the_published_index_and_updates_from_the_same_url() {
    // The publishing claim end to end, with nothing of this repo reachable but the two
    // things a stranger's host can reach: an index, and a tarball at the address it names.
    //
    // The fixture is the **actual shipped relay** — 51 files, a 172 KB `layout.mjs`, 25
    // golden screens, a `@scope/leaf` name whose `@` is in every archived path, and a
    // program with a shebang and an executable bit. That is the adversarial input for a
    // tarball round-trip; a two-file placeholder would prove none of it.
    if !tar_available() {
        eprintln!("SKIP: tar is not on PATH");
        return;
    }
    let dir = dir_with_config(SERVICES);
    let packing = TempDir::new().expect("a packing dir");
    let tarball = serve_tarball("afkd-web-top.tar.gz", pack_release(packing.path(), None));
    let index = serve_index(&index_listing(&tarball.url));
    let pointed = [("AFKD_PLUGIN_INDEX_URL", index.url.as_str())];

    let out = run_subcommand_args_with_env(dir.path(), &["install", NAME], &pointed);
    let report = String::from_utf8_lossy(&out.stdout).into_owned();
    let fault = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{report}{fault}");

    let version = manifest_version();
    assert!(
        report.contains(&format!("Installed {NAME} {version} (companion)")),
        "the report names the scoped spelling, the version and the shape: {report}"
    );
    assert_eq!(
        index.hits(),
        1,
        "a bare name resolves through the index once"
    );
    assert_eq!(tarball.hits(), 1, "…and fetches the asset it named");

    // The tree is placed whole, under the scope, with the archive's own wrapper stepped
    // through rather than planted — and the program still executable, since there is no
    // build step and what is placed is what the daemon runs.
    let placed = plugins_root(dir.path()).join("@afkd").join("web-top");
    for leaf in [
        "afkd-plugin.toml",
        "web-top",
        "index.html",
        "top.mjs",
        "layout.mjs",
        "session.mjs",
        "fixtures/snapshot.jsonl",
        "goldens/overview-100x30.txt",
    ] {
        assert!(
            placed.join(leaf).is_file(),
            "the install placed {leaf} out of the archive"
        );
    }
    assert!(
        !placed.join("afkd-web-top").exists(),
        "the archive's one wrapper directory is stepped through, not placed"
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| {
        std::fs::metadata(path)
            .expect("stat the program")
            .permissions()
            .mode()
    };
    assert_eq!(
        mode(&placed.join("web-top")) & 0o111,
        0o111,
        "the executable bit survives the tarball round-trip"
    );

    let listed = |args: &[&str]| -> Vec<String> {
        let out = run_subcommand_args_with_env(dir.path(), args, &pointed);
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find(|line| line.split_whitespace().next() == Some(NAME))
            .map(|line| line.split_whitespace().map(str::to_string).collect())
            .unwrap_or_else(|| panic!("`afkd {args:?}` never listed {NAME}"))
    };
    let row = listed(&["plugins"]);
    assert_eq!(row.get(1).map(String::as_str), Some(version.as_str()));
    assert_eq!(row.get(2).map(String::as_str), Some("companion"));
    assert_eq!(
        row.last().map(String::as_str),
        Some(tarball.url.as_str()),
        "the recorded source is the URL the index gave, verbatim: {row:?}"
    );
    // …and in the placed manifest's own bytes, which is what `update` re-resolves later.
    // Read directly rather than only through the column, since the column is a rendering
    // of it and the two could not both be wrong in the same direction by accident.
    let recorded = std::fs::read_to_string(placed.join("afkd-plugin.toml")).expect("the manifest");
    assert!(
        recorded.contains(&format!("source = \"{}\"", tarball.url)),
        "the placed manifest does not record the fetched URL verbatim:\n{recorded}"
    );

    // The forge moves the fixed tag onto a newer release. `update` must find it at the
    // address it recorded — and must not go back to the index to do so, which is the whole
    // reason the tag is fixed rather than versioned.
    tarball.publish(pack_release(packing.path(), Some("0.2.0")));
    let out = run_subcommand_args_with_env(dir.path(), &["update", NAME], &pointed);
    let report = String::from_utf8_lossy(&out.stdout).into_owned();
    let fault = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{report}{fault}");

    let row = listed(&["plugins"]);
    assert_eq!(
        row.get(1).map(String::as_str),
        Some("0.2.0"),
        "the update picked up the newer release at the same URL: {row:?}"
    );
    assert_eq!(
        row.last().map(String::as_str),
        Some(tarball.url.as_str()),
        "…and the recorded source is unchanged: {row:?}"
    );
    assert_eq!(
        index.hits(),
        1,
        "`update` re-read the index; it must re-fetch the source it recorded"
    );
    assert_eq!(tarball.hits(), 2, "…which is one more fetch of that URL");
    assert_eq!(
        mode(&placed.join("web-top")) & 0o111,
        0o111,
        "the executable bit survives the update too"
    );
}

#[test]
fn the_daemon_runs_the_relay_and_the_stream_climbs() {
    // The block says `port 0`, so the port the relay answers on is one it could only
    // have got by reading its own settings. The page comes up, the stream opens with this
    // subscriber's own id and the daemon's welcome, the first forwarded frame is the
    // snapshot — and the count **rises** with nothing fired, because the daemon's
    // once-a-second `host_load` is on the wire. No browser runs in this suite, so the
    // page's own "connected + count" is guarded at its source: the module the page loads is
    // the oracle for what a browser would do with those events.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving(&config_with_block("  port 0\n"));

    let (status, head, page) = get(port, "/");
    assert_eq!(status, 200, "GET /: {page}");
    assert!(
        head.contains("Content-Type: text/html"),
        "the page is served as HTML: {head}"
    );
    assert!(
        page.starts_with("<!doctype html>") && page.contains(r#"src="/top.mjs""#),
        "the page is one self-contained document loading the module beside it: {page}"
    );
    assert!(
        !page.contains("http://") && !page.contains("https://"),
        "no CDN, no bundler: the page fetches nothing off the host"
    );

    let (status, head, module) = get(port, "/top.mjs");
    assert_eq!(status, 200, "GET /top.mjs: {module}");
    assert!(
        head.contains("Content-Type: text/javascript"),
        "a module is served as javascript or the browser refuses it: {head}"
    );
    assert!(
        module.contains(r#"new EventSource("/stream")"#),
        "the module opens the stream this relay serves: {module}"
    );
    for event in ["stream", "welcome", "refused", "closed", "bye"] {
        assert!(
            module.contains(&format!(r#"addEventListener("{event}""#)),
            "the module listens for the `{event}` event the relay deals"
        );
    }

    // The live half.
    let mut sse = Sse::admitted(port);
    sse.handshake();
    let snapshot = sse.frame(BUDGET);
    assert_eq!(
        snapshot["meta"], "snapshot",
        "the first forwarded frame is the attach snapshot: {snapshot:#}"
    );
    let names: Vec<&str> = snapshot["services"]
        .as_array()
        .expect("the snapshot carries a services array")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        names.contains(&BUSY) && names.contains(&"never"),
        "…verbatim, wide glyphs and namespace intact: {names:?}"
    );

    // A count that rises, with nothing fired.
    for nth in 1..=2 {
        let frame = sse.frame(BUDGET);
        assert!(
            frame["type"].is_string(),
            "frame {nth} after the snapshot is a wire frame: {frame:#}"
        );
    }

    daemon.signal(libc::SIGTERM);
    let out = daemon.reap(BUDGET);
    assert_eq!(out.status.code(), Some(0), "a clean drain");
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("daemon log");
    assert!(
        log.contains(&format!("companion {NAME}: started")),
        "the daemon ran the companion:\n{log}"
    );
    assert!(
        !log.contains(&format!("companion {NAME}: err")),
        "the relay wrote nothing to stderr for the whole run:\n{log}"
    );
    assert!(
        log.contains(&format!("companion {NAME}: stopped (eof)")),
        "…and it went on the EOF, not on the grace expiring:\n{log}"
    );
}

#[test]
fn two_subscribers_each_get_their_own_snapshot_and_the_third_is_refused() {
    // The whole reason this relay holds no model: a second browser is a second **attach**,
    // so it gets its own `meta.snapshot` rather than joining tab one mid-stream. The ceiling
    // is real, it says so in a sentence, and it is released when a subscriber goes — the
    // relay learns that on its next write, which against a live daemon is within the second.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }
    let (_daemon, _dir, port) = daemon_serving(&config_with_block("  port 0\n  max_clients 2\n"));

    let mut first = Sse::admitted(port);
    let id_first = first.handshake();
    assert_eq!(
        first.frame(BUDGET)["meta"],
        "snapshot",
        "the first subscriber is seeded"
    );

    let mut second = Sse::admitted(port);
    let id_second = second.handshake();
    assert_eq!(
        second.frame(BUDGET)["meta"],
        "snapshot",
        "…and so is the second, on its own attach rather than tab one's mid-stream"
    );
    assert_ne!(
        id_first, id_second,
        "two subscribers are two attaches, so they are two ids"
    );

    let (status, body) = refused_stream(port);
    assert_eq!(status, 503, "the third is past the ceiling: {body}");
    assert!(
        body.contains("max_clients") && body.lines().count() == 1,
        "…and it is told so in one sentence naming the setting: {body:?}"
    );

    // The slot comes back when a subscriber goes.
    drop(first);
    let deadline = Instant::now() + BUDGET;
    let mut admitted = loop {
        let (sse, _) = Sse::open(port);
        if sse.status == 200 {
            break sse;
        }
        assert!(
            Instant::now() < deadline,
            "the slot the closed subscriber held was never released"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let id_third = admitted.handshake();
    assert!(
        id_third != id_first && id_third != id_second,
        "the freed slot is a fresh attach, not the dead one's: {id_third}"
    );
    assert_eq!(
        admitted.frame(BUDGET)["meta"],
        "snapshot",
        "…seeded like every other"
    );
}

#[test]
fn a_fire_from_one_tab_arrives_on_every_stream() {
    // The daemon fans each engine event out to every attached client, so a command
    // posted onto **one** subscriber's attach is seen by both — which is what makes the
    // per-subscriber design safe rather than isolating. Two negatives ride along, because
    // they are claims about what does **not** reach the socket: a verb outside the control
    // wire's vocabulary, and a stream id that names no attach.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }
    let (_daemon, dir, port) = daemon_serving(&config_with_block("  port 0\n"));

    let mut one = Sse::admitted(port);
    let id_one = one.handshake();
    one.frame(BUDGET);
    let mut two = Sse::admitted(port);
    two.handshake();
    two.frame(BUDGET);

    // Neither of these may reach the wire, so both are posted **before** the real fire: the
    // service they name has a file on disk that must still be absent afterwards.
    let (status, body) = post_command(
        port,
        &serde_json::json!({"stream": id_one, "command": "detonate", "service": "never"}),
    );
    assert_eq!(status, 400, "a verb the wire has no command for: {body}");
    assert!(
        body.contains("detonate") && body.contains("restart"),
        "…named, alongside the vocabulary it is not in: {body}"
    );
    let (status, body) = post_command(
        port,
        &serde_json::json!({"stream": "0123456789abcdef", "command": "fire", "service": "never"}),
    );
    assert_eq!(status, 404, "a stream id that names no attach: {body}");
    let (status, body) = post_command(
        port,
        &serde_json::json!({"stream": id_one, "command": "fire"}),
    );
    assert_eq!(status, 400, "a service verb with no service: {body}");

    // …and the one that must.
    let (status, body) = post_command(
        port,
        &serde_json::json!({"stream": id_one, "command": "fire", "service": BUSY}),
    );
    assert_eq!(status, 200, "POST /command: {body}");

    for (label, sse) in [("the posting tab", &mut one), ("the other tab", &mut two)] {
        let started = sse.frame_matching(BUDGET, |f| f["event"] == "fire_started");
        assert_eq!(
            started["service"], BUSY,
            "{label} sees the fire, wide glyphs and namespace intact: {started:#}"
        );
    }

    // The fire really ran, and the negative control really did not.
    let deadline = Instant::now() + BUDGET;
    while !dir.path().join("fired.txt").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        dir.path().join("fired.txt").exists(),
        "the fire the page posted reached the engine and ran"
    );
    assert!(
        !dir.path().join("never.txt").exists(),
        "a refused command wrote nothing to the socket: `never` ran"
    );
}

#[test]
fn killing_the_daemon_ends_every_stream_and_a_restart_reconnects() {
    // A daemon that dies takes its companion's stdin with it, which is the relay's
    // stop signal: every open stream ends and the port is freed. The port is **fixed**
    // here, so the second daemon serves the same address the first did — which is also the
    // guard that the orphaned relay really exited, because a lingering one would hold the
    // port and redden the restart.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }
    let port = free_loopback_port();
    let config = config_with_block(&format!("  port {port}\n"));
    let dir = dir_with_config(&config);
    let (out, err, code) = install_relay(dir.path());
    assert_eq!(code, Some(0), "installing the shipped relay: {out}{err}");

    let first = spawn_headless_streaming(dir.path(), &[]);
    assert_eq!(
        relay_port(dir.path()),
        port,
        "the relay bound the port its block named"
    );
    let mut sse = Sse::admitted(port);
    sse.handshake();
    assert_eq!(sse.frame(BUDGET)["meta"], "snapshot", "the stream is live");

    first.signal(libc::SIGKILL);
    let _ = first.reap(BUDGET);
    assert!(
        sse.ends_within(BUDGET),
        "an open stream outlived the daemon that fed it"
    );
    let deadline = Instant::now() + BUDGET;
    while TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(
            Instant::now() < deadline,
            "something is still accepting on 127.0.0.1:{port}; the relay outlived its daemon"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // The crash released the run lock, so a second daemon comes up over the same home and
    // starts its own relay on the same address. Nothing reconnects by itself: the daemon
    // restarting the relay and the page reopening its stream are the two moving parts.
    std::fs::remove_file(daemon_log(dir.path())).expect("clear the daemon log");
    let second = spawn_headless_streaming(dir.path(), &[]);
    assert_eq!(
        relay_port(dir.path()),
        port,
        "the second daemon's relay took the same address"
    );
    let mut reopened = Sse::admitted(port);
    reopened.handshake();
    assert_eq!(
        reopened.frame(BUDGET)["meta"],
        "snapshot",
        "a reopened stream is seeded like any other"
    );
    second.signal(libc::SIGTERM);
    let _ = second.reap(BUDGET);
}

#[test]
fn the_static_allowlist_serves_three_extensions_and_nothing_else() {
    // This needs an oracle of its own: the relay runs unconfined with the daemon's
    // privileges, so what a browser can read out of its directory is a security-shaped
    // claim. The allowlist is by extension **and** by segment — a nested path, a traversal,
    // a percent-encoded traversal, the manifest, the README and the program itself are each
    // a 404 with a sentence.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }
    let (_daemon, dir, port) = daemon_serving(&config_with_block("  port 0\n"));

    // A file with an **allowlisted extension** outside the plugin directory, placed where
    // a traversal would really reach it: the tree is installed at
    // `<home>/.config/afkd/plugins/@afkd/web-top`, so five `..` land on `<home>`. Without
    // it the traversals below are refused by the extension check alone and the
    // one-segment rule is never exercised.
    const SECRET: &str = "<!doctype html>the operator's own files";
    std::fs::write(dir.path().join("secret.html"), SECRET).expect("plant the file");

    for (path, kind) in [
        ("/", "text/html"),
        ("/index.html", "text/html"),
        ("/top.mjs", "text/javascript"),
        ("/fold.mjs", "text/javascript"),
        ("/keymap.mjs", "text/javascript"),
        ("/layout.mjs", "text/javascript"),
        ("/session.mjs", "text/javascript"),
        ("/input.mjs", "text/javascript"),
        ("/paint.mjs", "text/javascript"),
        ("/dashboard.css", "text/css"),
    ] {
        let (status, head, body) = get(port, path);
        assert_eq!(status, 200, "GET {path}: {body}");
        assert!(
            head.contains(kind),
            "GET {path} is served as {kind}: {head}"
        );
    }

    // A name past `NAME_MAX`, built rather than spelled: it reaches `open()` like any other
    // miss and has to come back reading the same.
    let too_long = format!("/{}.html", "a".repeat(5000));

    for path in [
        "/README.md",
        "/afkd-plugin.toml",
        "/web-top",
        "/sub/dir.mjs",
        "/../../etc/passwd",
        "/%2e%2e%2f%2e%2e%2fetc%2fpasswd",
        "/../../../../../secret.html",
        "/%2e%2e%2f%2e%2e%2f%2e%2e%2f%2e%2e%2f%2e%2e%2fsecret.html",
        "/.hidden.html",
        "/absent.html",
        // The three shapes that are refused by what `open()` would *raise*, not by what it
        // would find. An embedded NUL raises `ValueError`, which no `except OSError` catches:
        // unguarded it answers nothing at all and writes a traceback to the stderr the daemon
        // copies into its log — so it passes every check above (one segment, no leading dot,
        // an allowlisted extension) and has to be refused by name.
        "/%00.html",
        "/index%00.html",
        // A malformed escape `unquote` leaves standing, and a name no filesystem will take.
        "/%zz.html",
        too_long.as_str(),
    ] {
        let (status, _, body) = get(port, path);
        assert_eq!(status, 404, "GET {path} must not be served: {body}");
        assert_eq!(
            body.lines().count(),
            1,
            "…and the refusal is one sentence: {body:?}"
        );
        assert!(!body.contains("Traceback"), "…never a traceback: {body}");
    }
    // The negative control for the whole leg: a traversal must not merely 404, it must not
    // have read anything either — and the file it aimed at is one this test knows is there,
    // with an extension the allowlist does admit, so only the one-segment rule stands
    // between the two.
    for path in [
        "/../../../../../secret.html",
        "/%2e%2e%2f%2e%2e%2f%2e%2e%2f%2e%2e%2f%2e%2e%2fsecret.html",
    ] {
        let (_, _, body) = get(port, path);
        assert!(
            !body.contains("the operator's own files"),
            "GET {path} served a file outside the plugin directory: {body}"
        );
    }
    // The other half of every refusal above: the browser is told, and the **operator** is
    // not. The relay's stderr is the daemon's log, so an unhandled exception on this route
    // is a traceback any client that can reach the port can pump into it at will.
    let log = wait_for_daemon_log(
        dir.path(),
        &format!("companion {NAME}: err"),
        Duration::from_secs(2),
    );
    assert!(
        !log.contains(&format!("companion {NAME}: err")),
        "a refused path wrote to the relay's stderr:\n{log}"
    );
}

#[test]
fn a_bad_setting_is_one_sentence_and_exit_one() {
    // A start failure has to be a **sentence and an exit**, never a traceback and never a
    // companion that came up wrong: the daemon's ladder parks a plugin that keeps failing,
    // and the operator's only view of why is the line this writes. The stub is the oracle
    // because a real daemon refuses these at `validate` and never spawns the child.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }
    for (settings, key) in [
        (serde_json::json!({"port": "eight"}), "port"),
        (serde_json::json!({"port": "70000"}), "port"),
        (serde_json::json!({"port": true}), "port"),
        (serde_json::json!({"max_clients": "0"}), "max_clients"),
        (serde_json::json!({"max_clients": "65"}), "max_clients"),
        (serde_json::json!({"bind": ""}), "bind"),
        (serde_json::json!({"runs_dir": "runs"}), "runs_dir"),
        (serde_json::json!({"log_lines": "0"}), "log_lines"),
        (serde_json::json!({"log_lines": "100001"}), "log_lines"),
        (serde_json::json!({"log_lines": "lots"}), "log_lines"),
    ] {
        let mut stub = Stub::spawn_with(settings.clone());
        assert_eq!(
            stub.exit_code(BUDGET),
            1,
            "{settings} must be a start failure:\n{}",
            stub.stderr()
        );
        let stderr = stub.stderr();
        assert_eq!(
            stderr.lines().count(),
            1,
            "{settings} is **one** sentence: {stderr:?}"
        );
        assert!(
            stderr.contains(&format!("`{key}`")) && !stderr.contains("Traceback"),
            "{settings} names the key and is not a traceback: {stderr}"
        );
        assert!(
            stub.stdout_line(Duration::from_millis(200)).is_none(),
            "{settings} must not answer the `hello` ok; the daemon has to see a start failure"
        );
    }

    // …and the two ways the `hello` itself can be wrong, before a setting is even read.
    let mut junk = Stub::spawn(|_| "this is not json".to_string());
    assert_eq!(junk.exit_code(BUDGET), 1, "{}", junk.stderr());
    assert!(
        junk.stderr().contains("not JSON") && !junk.stderr().contains("Traceback"),
        "a malformed hello is a sentence: {}",
        junk.stderr()
    );
    let mut skewed = Stub::spawn(|socket| {
        serde_json::json!({"call": "hello", "proto": 9, "name": NAME, "socket": socket}).to_string()
    });
    assert_eq!(skewed.exit_code(BUDGET), 1, "{}", skewed.stderr());
    let stderr = skewed.stderr();
    assert!(
        stderr.contains("skew") && stderr.contains("v1") && stderr.contains("v9"),
        "a plugin-protocol skew names both versions: {stderr}"
    );
}

#[test]
fn a_rejected_handshake_and_an_over_cap_line_each_end_one_stream() {
    // Two things a conforming daemon cannot show, so the stub is the only honest oracle:
    // it never rejects a correct hello, and it never writes a line past the 64 KiB cap both
    // ends hold. Both are per-**subscriber** faults — they end that one stream with its own
    // named event and leave the relay serving, which is the posture a relay with no model
    // can afford and a folding client cannot.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the relay is python");
        return;
    }

    // (a) A refusal crosses verbatim and closes the stream.
    let refusal = "this endpoint is password-gated and your hello carried none";
    let stub = Stub::spawn_with(serde_json::json!({"port": "0"}));
    stub.expect_hello_reply();
    let port = stub.serving_port();
    let mut sse = Sse::admitted(port);
    let (event, payload) = sse.named(BUDGET);
    assert_eq!(event, "stream", "the id comes first: {payload}");
    let _wire = stub.handshake(serde_json::json!({
        "afkd": "reject", "proto": 1, "message": refusal
    }));
    let (event, payload) = sse.named(BUDGET);
    assert_eq!(
        event, "refused",
        "a rejected attach is named as one: {payload}"
    );
    assert_eq!(
        payload["message"], refusal,
        "the daemon's own sentence crosses verbatim: {payload}"
    );
    assert!(
        sse.ends_within(BUDGET),
        "a refused stream is closed, not left half-open"
    );

    // (b) A line past the cap ends that stream with `error` — and is **not** forwarded, no
    //     matter how the bytes were chunked on the way in. The terminator arrives in the
    //     same write as the body here on purpose: a cap judged per `recv` rather than per
    //     line lets exactly this through.
    let stub = Stub::spawn_with(serde_json::json!({"port": "0"}));
    stub.expect_hello_reply();
    let port = stub.serving_port();
    let mut sse = Sse::admitted(port);
    sse.named(BUDGET);
    let mut wire = stub.handshake(serde_json::json!({
        "afkd": "welcome", "proto": 1, "daemon": "0.0.0-stub", "auth": "none"
    }));
    let (event, _) = sse.named(BUDGET);
    assert_eq!(event, "welcome");
    let huge = format!(
        r#"{{"type":"log","service":"{BUSY}","stream":"stdout","line":"{}"}}"#,
        "ラ".repeat(30_000)
    );
    assert!(huge.len() > 64 * 1024, "the fixture is really over the cap");
    wire.send_raw(&huge);
    let (event, payload) = sse.named(BUDGET);
    assert_eq!(
        event, "error",
        "an over-cap line is named as one: {payload}"
    );
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("65536")),
        "…quoting the cap it broke: {payload}"
    );
    assert!(
        sse.ends_within(BUDGET),
        "…and that one stream ends rather than resyncing mid-frame"
    );
    assert!(
        stub.stderr().is_empty(),
        "nothing goes to stderr: the browser is the party that needs telling, and a \
         daemon-log line per over-cap frame would be the wrong place: {}",
        stub.stderr()
    );
}

#[test]
fn the_plugin_tree_imports_nothing_outside_the_standard_library() {
    // The manifest declares no `build` line, so the tree installs on a host with no
    // toolchain — which is only true while every import resolves out of the standard
    // library. The allowlist is written here rather than derived, so a new import is a
    // deliberate edit to this file and not a silent dependency; when python3 is present the
    // interpreter's own `sys.stdlib_module_names` is the real oracle on top.
    const ALLOWED: &[&str] = &[
        "http",
        "json",
        "os",
        "socket",
        "stat",
        "sys",
        "threading",
        "urllib",
    ];

    let mut imported: Vec<(String, String)> = Vec::new();
    for entry in std::fs::read_dir(plugin_root()).expect("read the plugin tree") {
        let path = entry.expect("a directory entry").path();
        if !path.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        // Matched by shebang, not by extension: the program is `web-top`, with no suffix.
        let is_python = path.extension().is_some_and(|e| e == "py")
            || text.starts_with("#!/usr/bin/env python3");
        if !is_python {
            continue;
        }
        let file = path
            .file_name()
            .expect("a leaf")
            .to_string_lossy()
            .into_owned();
        for line in text.lines() {
            let module = line
                .strip_prefix("import ")
                .or_else(|| line.strip_prefix("from "))
                .map(|rest| rest.split([' ', '.', ',']).next().unwrap_or("").to_string());
            if let Some(module) = module.filter(|m| !m.is_empty()) {
                imported.push((file.clone(), module));
            }
        }
    }
    assert!(
        imported.iter().any(|(file, _)| file == "web-top"),
        "the walk found the relay itself; it collected {imported:?}"
    );
    for (file, module) in &imported {
        assert!(
            ALLOWED.contains(&module.as_str()),
            "{file} imports `{module}`, which is not in this test's allowlist — add it here \
             deliberately, and only if it is standard library"
        );
    }

    if !python3_available() {
        eprintln!("skipping the interpreter's own oracle: python3 is not on PATH");
        return;
    }
    let probe = format!(
        "import sys; print(','.join(m for m in {:?} if m not in sys.stdlib_module_names))",
        ALLOWED
    );
    let out = Command::new(python3_path())
        .args(["-c", &probe])
        .output()
        .expect("run python3");
    let outside = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        outside.is_empty(),
        "this test's allowlist names {outside}, which python does not ship"
    );
}

/// Whether `node` is on PATH — the `python3_available` idiom, so a node-less CI image skips
/// this leg loudly rather than reddening. `node --test` is the only runner the plugin's
/// javascript has, and this is the only place `cargo test` reaches it.
fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn the_plugins_own_suites_run_under_node() {
    // The plugin's fold, its keymap, its layout, its session, its key seam and its painter are
    // javascript, and nothing in `ci.yml` runs javascript. Rather than grow the workflow a node step, the gate lives here: `cargo
    // test` shells out to `node --test` over each of the plugin's own suites and fails on its
    // exit code, so a broken fold — or a dashboard that stopped laying out the way its
    // committed golden screens say it does — reddens the same run a broken crate does.
    //
    // All six are fixture-driven — every expectation comes off the recorded captures under
    // `fixtures/` — so this leg also proves those files are still readable and still hold the
    // variety each test opens by asserting. Two of them reach further still: `keymap.test.mjs`
    // reads `crates/config/src/keymap.rs` and holds the page's transcription of `DEFAULT_KEYS`
    // to it row for row, so a rebind in the Rust reddens the javascript in the same run.
    if !node_available() {
        eprintln!("skipping: node is not on PATH, and the plugin's suites are javascript");
        return;
    }
    let mut passed = 0u32;
    for name in [
        "fold.test.mjs",
        "keymap.test.mjs",
        "layout.test.mjs",
        "paint.test.mjs",
        "session.test.mjs",
        "input.test.mjs",
    ] {
        let suite = plugin_root().join(name);
        assert!(suite.is_file(), "{name} ships beside the module it covers");

        let out = Command::new("node")
            .arg("--test")
            .arg(&suite)
            .current_dir(plugin_root())
            .output()
            .expect("run node --test");
        let report = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "`node --test {}` is red:\n{report}",
            suite.display()
        );
        // A runner that found no test file exits 0 with nothing run, which would make this
        // leg a silent pass forever.
        passed += report
            .lines()
            .find_map(|line| line.trim().strip_prefix("# pass "))
            .or_else(|| {
                report
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("ℹ pass "))
            })
            .and_then(|n| n.trim().parse::<u32>().ok())
            .unwrap_or_else(|| panic!("node --test reported no pass count for {name}:\n{report}"));
    }
    // A floor over all six suites, so it only ever under-counts: a test added to any of them
    // is not a reason to touch this number, and a suite that stopped running is.
    assert!(passed >= 106, "the suites really ran ({passed} tests)");
}
