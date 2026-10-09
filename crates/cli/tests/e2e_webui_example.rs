//! End-to-end tests for the **shipped `@examples/web_ui` companion example** — the one
//! thing in the repo that exercises the whole plugin path at once: a real companion,
//! installed under a scoped name, configured by its settings file, run by the daemon,
//! serving a page that drives the daemon.
//!
//! `e2e_install.rs` drives the verbs that place a tree and `e2e_companion.rs` drives the
//! supervisor that runs one; this suite is the shipped example on top of both. Everything
//! here is what an operator would see: what `afkd install` printed, what the daemon log
//! says, what the page answers, and what the config's own service wrote to disk.
//!
//! The example is python3, so every python-driven leg **gates on `python3`** and skips
//! loudly without it ([`python3_available`], the `e2e_companion` idiom).
//!
//! Two shapes of daemon appear, deliberately:
//!
//! - The **real** one, for everything an operator can see. That is the oracle for the
//!   install, the page, the runs it drives and the drain.
//! - A **stub** ([`Stub`]) — a `UnixListener` in a temp dir with the example spawned as the
//!   test's own child — for the three things a real daemon cannot show. A cleanly stopped
//!   companion's exit **code** never reaches the daemon log (`companion.rs` breaks on the
//!   stop latch before the `exited` narration), the pre-snapshot window cannot be held open
//!   from outside, and a rejected or version-skewed handshake cannot be dealt by a daemon
//!   that speaks the protocol correctly. Being the parent is the only honest oracle for all
//!   three.
//!
//! Every blocking read is bounded by a deadline or a socket timeout: a frame that never
//! arrives must **fail**, not hang. No network anywhere — the only sockets are the daemon's
//! own and a loopback listener the example binds.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::*;
use tempfile::TempDir;

// --- the shipped tree --------------------------------------------------------------

/// The example's name, as the manifest spells it and every verb reads it back.
const NAME: &str = "@examples/web_ui";

/// The example's root — the directory `afkd install` takes, reached from this crate the
/// way the doc manuals are. Canonicalized, because the install report echoes the resolved
/// path and the test compares against it.
fn example_root() -> PathBuf {
    let root = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/plugins/@examples/web_ui"
    );
    std::fs::canonicalize(root).expect("the shipped example resolves")
}

/// The version the shipped manifest declares — **parsed**, so a version bump moves the
/// example and not this file.
fn manifest_version() -> String {
    let manifest =
        std::fs::read_to_string(example_root().join("afkd-plugin.toml")).expect("the manifest");
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = "))
        .map(|value| value.trim().trim_matches('"').to_string())
        .expect("the manifest declares a version")
}

/// The skill the example ships, as text — the agent-facing half of the tree.
fn shipped_skill() -> String {
    std::fs::read_to_string(example_root().join("skills/board-tour/SKILL.md"))
        .expect("the shipped skill")
}

/// The field names the skill's tables name, one `Vec` per table, in file order. A table is
/// a run of `|` lines; the name is the first cell's single backticked word, so the header
/// and the `|---|` rule contribute nothing.
fn skill_field_tables() -> Vec<Vec<String>> {
    let mut tables: Vec<Vec<String>> = Vec::new();
    let mut open = false;
    for line in shipped_skill().lines() {
        let line = line.trim();
        if !line.starts_with('|') {
            open = false;
            continue;
        }
        if !open {
            tables.push(Vec::new());
            open = true;
        }
        let first = line
            .trim_matches('|')
            .split('|')
            .next()
            .unwrap_or("")
            .trim();
        if let Some(name) = first.strip_prefix('`').and_then(|r| r.strip_suffix('`')) {
            tables
                .last_mut()
                .expect("a table is open")
                .push(name.to_string());
        }
    }
    tables
}

// --- the fixtures ------------------------------------------------------------------

/// The services the page has to render: `main`'s two, beside the `ops` package's one
/// ([`OPS`]).
///
/// `never` is the negative control leg E runs nothing at, and `service(manual)` keeps it
/// running only when something asks. `cron` is the other shape the board has to render: a
/// service with a **schedule**, so the page has a countdown to show. Without it every
/// `next_ms` on the board is `null` and the cadence column is untested.
const SERVICES: &str = r#"import "core"; import "core:interval"; import "core:manual"
never :: service(manual) {
  on_run(run: core.Run) {
    $ touch never.txt
  }
}

cron :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#;

/// The `ops` package, holding the busy service. It is **packaged and wide-glyph on
/// purpose**: its name has to survive the JSON model, a `POST /command` round trip and the
/// daemon's own `[name]`-prefixed log lines, its description and output carry wide text,
/// and its `group` is a prefix of its own qualified name — the shape that makes a naive page
/// print the package twice.
const OPS: &str = r#"import "core"; import "core:manual"
monitor :: service(manual) {
  description "ウェブ — the wide one"

  on_run(run: core.Run) {
    $ touch ran.txt
    $ echo ライン one
  }
}
"#;

/// The busy service's fully-qualified name, as the wire carries it.
const BUSY: &str = "ops.monitor";

/// A home holding [`SERVICES`] and [`OPS`], plus the shipped example's settings file
/// (`plugins/@examples/web_ui.afkd`, lang-v2 §16.4) holding `settings` — the file that
/// configures an installed companion, which under a v2 config runs whether or not it has
/// one.
fn config_with_settings(settings: &str) -> TempDir {
    let dir = dir_with_tree(SERVICES, &[("ops", OPS)]);
    write_settings(dir.path(), settings);
    dir
}

/// (Re)write the shipped example's settings file in `home`.
fn write_settings(home: &Path, settings: &str) {
    write_sibling(home, &format!("plugins/{NAME}.afkd"), settings);
}

/// Install the shipped example into `home` through the real verb.
fn install_example(home: &Path) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(home, &["install", &example_root().display().to_string()]);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

// --- budgets ------------------------------------------------------------------------

/// How long a daemon-log line, a page reply or a child's exit may take. Generous, because
/// it bounds a failure rather than timing a success.
const BUDGET: Duration = Duration::from_secs(20);

/// The per-read timeout on every socket this file opens, so a peer that goes quiet fails
/// the leg at its own deadline instead of wedging the test binary.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

// --- the daemon log ------------------------------------------------------------------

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

/// The port the companion's own serving line announced, off the daemon log that pumped it.
fn serving_port(log: &str) -> Option<u16> {
    log.rsplit_once("serving http://127.0.0.1:")
        .map(|(_, rest)| rest)
        .map(|rest| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|digits| digits.parse().ok())
}

/// Start a headless daemon over the home [`config_with_settings`] seeds with `settings`, with
/// the example installed, and wait for the page it serves. Returns the daemon, its `$HOME`,
/// and the port the companion bound.
fn daemon_serving(settings: &str) -> (StreamingDaemon, TempDir, u16) {
    let dir = config_with_settings(settings);
    let (out, err, code) = install_example(dir.path());
    assert_eq!(code, Some(0), "installing the shipped example: {out}{err}");

    let daemon = spawn_headless_streaming(dir.path(), &[]);
    let log = wait_for_daemon_log(dir.path(), "serving http://127.0.0.1:", BUDGET);
    let port = serving_port(&log)
        .unwrap_or_else(|| panic!("the companion never announced a port:\n{log}"));
    (daemon, dir, port)
}

// --- a minimal HTTP client -----------------------------------------------------------

/// One HTTP/1.1 exchange against the page: send `request`, read to EOF, and split the
/// reply into its status code and body. `Connection: close` on the way out is what makes
/// "read to EOF" the whole answer, and the read timeout is what makes a page that stops
/// answering a failure rather than a hang.
fn http(port: u16, request: &str) -> (u16, String) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("the page's listener accepts a connection");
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
    (status, body.to_string())
}

fn get(port: u16, path: &str) -> (u16, String) {
    http(
        port,
        &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
    )
}

/// `POST /command` with `body` — the exact shape the page's own buttons send.
fn post_command(port: u16, body: &str) -> (u16, String) {
    http(
        port,
        &format!(
            "POST /command HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}

/// `GET /state`, parsed.
fn state(port: u16) -> serde_json::Value {
    let (status, body) = get(port, "/state");
    assert_eq!(status, 200, "GET /state: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("/state is not JSON ({e}):\n{body}"))
}

/// One service's view out of a `/state` body, or a panic naming what the body did hold.
fn service_view(state: &serde_json::Value, name: &str) -> serde_json::Value {
    state["services"]
        .as_array()
        .expect("/state carries a services array")
        .iter()
        .find(|s| s["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("/state never named {name}:\n{state:#}"))
}

/// Poll `/state` until `pred` holds over `name`'s view, up to `budget`.
fn wait_for_service(
    port: u16,
    name: &str,
    budget: Duration,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + budget;
    loop {
        let view = service_view(&state(port), name);
        if pred(&view) || Instant::now() >= deadline {
            return view;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether anything is still accepting on `port`, polled until it stops (or `budget` runs
/// out). The shutdown half of the drain leg: a freed port is how an operator knows the
/// listener really went.
fn port_closed_within(port: u16, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Err(_) => return true,
            Ok(_) if Instant::now() >= deadline => return false,
            Ok(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

// --- the event stream ---------------------------------------------------------------

/// `GET /events`, held open on a socket with a read deadline.
struct Sse {
    reader: BufReader<TcpStream>,
}

impl Sse {
    /// Open the stream and consume its headers, returning them alongside.
    fn open(port: u16) -> (Sse, Vec<String>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the stream");
        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .expect("read timeout");
        stream
            .write_all(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .expect("write the request");
        let mut reader = BufReader::new(stream);
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).expect("read a header line");
            if read == 0 || line.trim().is_empty() {
                break;
            }
            headers.push(line.trim().to_string());
        }
        (Sse { reader }, headers)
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

    /// The next `data:` payload, decoded — or a panic naming what did arrive.
    fn payload(&mut self, budget: Duration) -> serde_json::Value {
        let deadline = Instant::now() + budget;
        let mut seen = Vec::new();
        while let Some(line) = self.line(deadline) {
            if let Some(json) = line.strip_prefix("data: ") {
                return serde_json::from_str(json)
                    .unwrap_or_else(|e| panic!("an SSE payload is not JSON ({e}): {json}"));
            }
            seen.push(line);
        }
        panic!("no payload arrived inside {budget:?}; the stream said {seen:?}");
    }

    /// The next `event:` line's name, or a panic. Payload lines in between are skipped.
    fn event(&mut self, budget: Duration) -> String {
        let deadline = Instant::now() + budget;
        let mut seen = Vec::new();
        while let Some(line) = self.line(deadline) {
            if let Some(name) = line.strip_prefix("event: ") {
                return name.to_string();
            }
            seen.push(line);
        }
        panic!("no event arrived inside {budget:?}; the stream said {seen:?}");
    }
}

// --- the stub daemon ------------------------------------------------------------------

/// The example spawned as the **test's own child**, against a hand-built daemon.
///
/// It carries a `Drop` that kills and reaps, so a failed assertion cannot leak a process
/// still holding a port.
struct Stub {
    dir: TempDir,
    listener: UnixListener,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Receiver<String>,
}

impl Stub {
    /// Bind a socket, spawn the example against it, and send it `hello(socket)` — which is
    /// a closure so a leg can hand it a malformed line or an impossible setting.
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
            .arg(example_root().join("web_ui"))
            .current_dir(example_root())
            .env("HOME", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr));
        let mut child = cmd.spawn().expect("spawn the shipped example");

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

    /// The ordinary `hello`: proto 2 (the manifest's), this plugin's name, the stub's
    /// socket, `settings`.
    fn spawn_with(settings: serde_json::Value) -> Stub {
        Stub::spawn(|socket| {
            serde_json::json!({
                "call": "hello",
                "proto": 2,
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

    /// Close stdin — the daemon's own shutdown signal.
    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    /// The next line the child wrote to stdout, or `None` at its deadline — a child that
    /// went quiet **and** one that died both read as "nothing came", which is what every
    /// caller wants to report against its own stderr.
    fn stdout_line(&self, budget: Duration) -> Option<String> {
        self.stdout.recv_timeout(budget).ok()
    }

    /// Read and check the `hello` reply, which is the only protocol the pipe carries.
    fn expect_hello_reply(&self) {
        let line = self.stdout_line(BUDGET).unwrap_or_else(|| {
            panic!("the example never answered the `hello`:\n{}", self.stderr())
        });
        let reply: serde_json::Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("the reply is not JSON ({e}): {line}"));
        assert_eq!(
            reply,
            serde_json::json!({"ok": true, "proto": 2}),
            "the `hello` reply is the one the protocol fixes"
        );
    }

    /// Accept the example's attach, bounded.
    fn accept(&self) -> Wire {
        let deadline = Instant::now() + BUDGET;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => return Wire::new(stream),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("the example never attached ({e}):\n{}", self.stderr()),
            }
        }
    }

    /// Accept, read the example's `hello`, and answer `reply`.
    fn handshake(&self, reply: serde_json::Value) -> Wire {
        let mut wire = self.accept();
        let hello = wire.recv();
        assert_eq!(
            hello,
            serde_json::json!({"afkd": "hello", "proto": 1}),
            "the example opens with the handshake the wire fixes"
        );
        wire.send(&reply);
        wire
    }

    /// Accept and welcome, the ordinary case.
    fn welcome(&self) -> Wire {
        self.handshake(serde_json::json!({
            "afkd": "welcome", "proto": 1, "daemon": "0.0.0-stub", "auth": "none"
        }))
    }

    /// The port the example announced on its serving line.
    fn serving_port(&self) -> u16 {
        let line = self
            .stdout_line(BUDGET)
            .unwrap_or_else(|| panic!("the example never announced a port:\n{}", self.stderr()));
        serving_port(&line).unwrap_or_else(|| panic!("no port on the serving line: {line}"))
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
                        panic!("the example was signalled, not exited:\n{}", self.stderr())
                    });
                }
                None if Instant::now() >= deadline => {
                    panic!(
                        "the example is still running after {budget:?}:\n{}",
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

/// The stub's side of the control wire: one reader, one writer, both bounded.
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
        assert!(read > 0, "the example closed the wire mid-conversation");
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
fn installing_the_shipped_example_places_a_companion_and_nothing_on_path() {
    // The tree in this repo is one `afkd install` takes as-is: it places under the
    // scoped name, lists as a companion at the manifest's own version, and puts **nothing**
    // on `PATH` — the negative control that the example really is run by the daemon and
    // never by the operator. Ungated on python: installing runs nothing, which is the same
    // claim as "no toolchain on the host".
    let dir = dir_with_tree(SERVICES, &[("ops", OPS)]);
    let (out, err, code) = install_example(dir.path());
    assert_eq!(code, Some(0), "{out}{err}");

    let version = manifest_version();
    assert!(
        out.contains(&format!("Installed {NAME} {version} (companion)")),
        "the report names the scoped spelling, the version and the shape: {out}"
    );
    assert!(
        out.contains(&example_root().display().to_string()),
        "…and the source it resolved: {out}"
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

    // The listing says what it supplies: no kind (it is a companion) but the one skill its
    // tree carries — the shipped worked example of a plugin-supplied skill.
    assert!(
        row.contains("skill board-tour"),
        "the listing names the skill the example ships: {row}"
    );

    // The tree is placed whole, two levels down, with the program still executable.
    let placed = plugins_root(dir.path()).join("@examples").join("web_ui");
    assert!(placed.join("afkd-plugin.toml").is_file(), "the manifest");
    assert!(placed.join("README.md").is_file(), "the README");
    // The skills directory travels with the tree — `install` moves it whole, so the skill
    // is reachable the moment the plugin is placed.
    assert!(
        placed.join("skills/board-tour/SKILL.md").is_file(),
        "the shipped skill"
    );
    let exec = placed.join("web_ui");
    assert!(exec.is_file(), "the program");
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

    let on_path: Vec<String> = std::fs::read_dir(dir.path().join(".local").join("bin"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        on_path.is_empty(),
        "`afkd install` placed {on_path:?} in ~/.local/bin; a companion is run by the daemon"
    );

    // …and `uninstall` takes the shipped name back, scope and all. The mechanism is proved
    // over planted doubles in `e2e_install.rs`; this ties it to the spelling the repo really
    // ships, so the scope afkd made for it is not left behind as litter.
    let removed = run_subcommand_args(dir.path(), &["uninstall", NAME]);
    assert_eq!(
        removed.status.code(),
        Some(0),
        "`afkd uninstall {NAME}`: {}{}",
        String::from_utf8_lossy(&removed.stdout),
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(
        !plugins_root(dir.path()).join("@examples").exists(),
        "the scope went with the last plugin in it"
    );
}

#[test]
fn the_daemon_runs_the_example_and_its_page_lists_the_services() {
    // The settings file says
    // `port 0`, so the port the page answers on is one the program could only have got by
    // reading its own settings. The board it serves is the daemon's, wide glyphs and package
    // and all.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving("port 0\n");

    let (status, page) = get(port, "/");
    assert_eq!(status, 200, "GET /: {page}");
    assert!(
        page.starts_with("<!doctype html>") && page.contains("<table>"),
        "the page is one self-contained document: {}",
        &page[..page.len().min(200)]
    );
    assert!(
        !page.contains("http://") && !page.contains("https://"),
        "no CDN, no bundler: the page fetches nothing off the host"
    );

    let board = state(port);
    assert_eq!(board["seeded"], true, "the snapshot arrived: {board:#}");
    let busy = service_view(&board, BUSY);
    assert_eq!(busy["state"], "armed", "the coarse state crosses: {busy:#}");
    assert_eq!(
        busy["trigger_label"], "Manual",
        "…and its cadence: {busy:#}"
    );
    assert_eq!(
        busy["group"], "ops",
        "…and its package, beside the qualified name rather than doubled into it"
    );
    assert_eq!(busy["icon"], "🔹", "…and the icon the board renders");
    service_view(&board, "never");

    // The cadence half: a scheduled service carries a countdown, and one with no schedule
    // carries none rather than a fabricated zero.
    assert_eq!(
        busy["next_ms"],
        serde_json::Value::Null,
        "a manual service has no next run to count down to: {busy:#}"
    );
    let first = service_view(&board, "cron")["next_ms"]
        .as_u64()
        .unwrap_or_else(|| panic!("the scheduled service carries no countdown:\n{board:#}"));
    assert!(
        first <= 3_600_000,
        "`every 1h` counts down from at most its own period, got {first}ms"
    );
    // …and it really counts: the wire's durations are relative and daemon-measured, so the
    // page advances them on **its own** monotonic clock rather than echoing the number it
    // was handed. A second read a beat later is lower, and by about the beat.
    std::thread::sleep(Duration::from_millis(400));
    let second = service_view(&state(port), "cron")["next_ms"]
        .as_u64()
        .expect("the countdown is still there");
    assert!(
        second < first && first - second >= 300,
        "the countdown is a stamp advanced locally, not a constant: {first}ms -> {second}ms"
    );

    // No browser runs in this suite, so the page's own render path is guarded at its
    // source. Both of these are claims nothing else here can catch:
    //
    // - the name cell is built from the **qualified** `name` alone. Prefixing it with
    //   `group` — which is a prefix of that very name — spells `ops` twice on every
    //   packaged row.
    // - the buttons offer exactly the five verbs `POST /command` accepts. `abandon` and
    //   `status` are on the wire and deliberately off the page, and leg E asserts the
    //   route refuses them; this is the half that keeps a button from appearing. The
    //   retired `fire`/`force` (ADR-0083 §1.4) are on neither.
    assert!(
        page.contains("+ s.name +") && !page.contains(r#"s.group + "::""#),
        "the page must render a qualified name once, not its package and then it again"
    );
    assert!(
        page.contains(r#"const VERBS = ["start", "stop", "restart", "run"];"#)
            && page.contains(r#"data-verb="reload""#),
        "the page offers the four per-service verbs and the global one"
    );
    for refused in ["abandon", "status", "fire", "force"] {
        assert!(
            !page.contains(refused),
            "the page grew a `{refused}` control, which the wire carries and it must not offer"
        );
    }

    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon still drains cleanly: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(dir);
}

#[test]
fn the_shipped_skill_describes_the_board_the_companion_really_serves() {
    // The skill is the one artifact here an **agent** follows, and nothing else in this
    // suite reads a word of it: the install leg asserts only that the file exists. So the
    // oracle is a live `/state` body off the real daemon — every field the skill's two
    // tables name is a key the board carries, and every key it carries is named, so the
    // tables can neither invent a field nor go quietly stale when the companion grows one.
    // The board is the rich one on purpose: a packaged wide-glyph service, a scheduled
    // one and a manual one, which is what fills `group`, `next_ms` and the nulls.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving("port 0\n");

    let board = state(port);
    assert_eq!(board["seeded"], true, "the snapshot arrived: {board:#}");

    let tables = skill_field_tables();
    assert_eq!(
        tables.len(),
        2,
        "the skill documents the reply and then one service's entry: {tables:?}"
    );
    let named = |table: &[String]| -> Vec<String> {
        let mut names = table.to_vec();
        names.sort();
        names
    };
    let keys = |value: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .unwrap_or_else(|| panic!("an object, got {value:#}"))
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(
        named(&tables[0]),
        keys(&board),
        "the skill's first table is the reply's own fields"
    );
    let busy = service_view(&board, BUSY);
    assert_eq!(
        named(&tables[1]),
        keys(&busy),
        "…and its second is a service entry's, over the namespaced wide-glyph row"
    );

    // The state vocabulary is the daemon's, not a paraphrase of it: every coarse word the
    // board actually carries is a word the skill spells.
    let skill = shipped_skill();
    for view in board["services"]
        .as_array()
        .expect("/state carries a services array")
    {
        let state = view["state"].as_str().expect("a coarse state word");
        assert!(
            skill.contains(&format!("`{state}`")),
            "the board reports `{state}`, which the skill never names"
        );
    }

    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon still drains cleanly: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(dir);
}

#[test]
fn every_verb_the_page_offers_reaches_the_daemon() {
    // The five verbs the page's buttons post really drive the daemon.
    // `run` is proved by the config's own side effect on disk — the strongest oracle there
    // is — and the other four by the daemon's own narration of the control it accepted.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving("port 0\n");

    let run = format!(r#"{{"command":"run","service":"{BUSY}"}}"#);
    let (status, body) = post_command(port, &run);
    assert_eq!(status, 200, "POST /command run: {body}");
    assert!(
        wait_for(&dir.path().join("ran.txt"), BUDGET),
        "the run the page posted never reached the service's `on_run` slot"
    );

    // …and the run's own output came back up the wire into the page's log ring, wide
    // glyphs intact through the `[name]` prefix the daemon puts on every line.
    let view = wait_for_service(port, BUSY, BUDGET, |s| {
        s["log"].as_array().is_some_and(|ring| ring.len() >= 2)
    });
    let ring: Vec<String> = view["log"]
        .as_array()
        .expect("a log ring")
        .iter()
        .map(|entry| entry["line"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        ring.iter()
            .any(|line| line.contains("[ops.monitor] [echo] ライン one")),
        "the service's own output is on the page: {ring:#?}"
    );

    for (verb, expect) in [
        ("stop", "stopped"),
        ("start", "armed"),
        ("restart", "armed"),
    ] {
        let body = format!(r#"{{"command":"{verb}","service":"{BUSY}"}}"#);
        let (status, reply) = post_command(port, &body);
        assert_eq!(status, 200, "POST /command {verb}: {reply}");
        let log = wait_for_daemon_log(dir.path(), &format!(": {verb} {BUSY}"), BUDGET);
        assert!(
            log.contains(&format!(": {verb} {BUSY}")),
            "the daemon never recorded the `{verb}` the page posted:\n{log}"
        );
        let view = wait_for_service(port, BUSY, BUDGET, |s| s["state"] == expect);
        assert_eq!(
            view["state"], expect,
            "…and the page saw the service settle after `{verb}`: {view:#}"
        );
    }

    let (status, reply) = post_command(port, r#"{"command":"reload"}"#);
    assert_eq!(status, 200, "POST /command reload: {reply}");
    let log = wait_for_daemon_log(dir.path(), "reload: Config reloaded", BUDGET);
    assert!(
        log.contains(": reload") && log.contains("reload: Config reloaded"),
        "the global verb needs no service and still reaches the daemon:\n{log}"
    );

    daemon.signal(libc::SIGINT);
    daemon.reap(BUDGET);
}

#[test]
fn the_stream_pushes_a_change_with_no_second_request() {
    // The stream is held open on one socket and the run is posted on another, so the
    // payload that arrives is a **push**. It cannot pass vacuously on the daemon's
    // once-a-second host-load traffic: only a fold that moved the model bumps the revision
    // the stream waits on.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving("port 0\n");

    let (mut sse, headers) = Sse::open(port);
    assert!(
        headers
            .iter()
            .any(|h| h == "Content-Type: text/event-stream"),
        "the stream announces itself as one: {headers:?}"
    );
    let seed = sse.payload(BUDGET);
    assert_eq!(seed["seeded"], true, "the stream opens with the board");
    let first = seed["revision"].as_u64().expect("a revision");

    let run = format!(r#"{{"command":"run","service":"{BUSY}"}}"#);
    let (status, body) = post_command(port, &run);
    assert_eq!(status, 200, "POST /command run: {body}");

    // Read pushes until the run shows, bounded — the busy edge and its log lines are
    // several folds, and each one is its own push.
    let deadline = Instant::now() + BUDGET;
    let mut saw_busy = false;
    let mut last = seed.clone();
    while Instant::now() < deadline && !saw_busy {
        last = sse.payload(BUDGET);
        let view = service_view(&last, BUSY);
        saw_busy =
            view["state"] == "busy" || view["outcome"].as_str().is_some_and(|o| !o.is_empty());
    }
    assert!(
        saw_busy,
        "the stream never pushed the run it was open across:\n{last:#}"
    );
    assert!(
        last["revision"].as_u64().expect("a revision") > first,
        "a push is a moved model, not a re-send: {first} → {}",
        last["revision"]
    );

    daemon.signal(libc::SIGINT);
    daemon.reap(BUDGET);
    drop(dir);
}

#[test]
fn an_unknown_verb_is_refused_and_nothing_reaches_the_wire() {
    // Three refusals, each with a sentence naming what it refused — and the negative
    // control that makes the claim about absence real: the service those commands named
    // has a side effect on disk, and it never happens.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving("port 0\n");

    // `abandon` and `status` are on the wire and deliberately not on the page, and the
    // retired `fire`/`force` are unknown to both (ADR-0083 §1.4).
    for verb in ["abandon", "status", "fire", "force", "nope"] {
        let body = format!(r#"{{"command":"{verb}","service":"never"}}"#);
        let (status, reply) = post_command(port, &body);
        assert_eq!(status, 400, "POST /command {verb}: {reply}");
        assert!(
            reply.contains(verb) && reply.contains("restart, run, reload"),
            "the refusal names the verb and what is on offer: {reply}"
        );
    }
    // …and a known verb with no service is refused the same way.
    let (status, reply) = post_command(port, r#"{"command":"run"}"#);
    assert_eq!(status, 400, "POST /command run with no service: {reply}");
    assert!(reply.contains("needs a service"), "{reply}");
    // …as is a body that is not JSON at all.
    let (status, reply) = post_command(port, "not json");
    assert_eq!(status, 400, "POST /command with junk: {reply}");

    // The negative control. One known-good verb after the refusals is the barrier: once the
    // daemon has recorded *that*, everything posted before it has been through the wire.
    let (status, reply) = post_command(port, r#"{"command":"reload"}"#);
    assert_eq!(status, 200, "POST /command reload: {reply}");
    let log = wait_for_daemon_log(dir.path(), "reload: Config reloaded", BUDGET);
    let stray: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("control from client") && line.contains("never"))
        .collect();
    assert!(
        stray.is_empty(),
        "a refused command reached the wire anyway: {stray:?}\n{log}"
    );
    assert!(
        !dir.path().join("never.txt").exists(),
        "the service a refused command named ran"
    );

    daemon.signal(libc::SIGINT);
    daemon.reap(BUDGET);
}

/// The v1 rule this test pins: under a v1 `afkd.conf`, an installed companion runs only once
/// a `plugin` block names it. v2 reverses it — installing is the opt-in (lang-v2 §16.1) — so
/// this test goes with the language, and it stays
/// on v1 through [`v1::dir_with_config`]. The services are the v1 spelling of [`SERVICES`]
/// and [`OPS`].
const V1_SERVICES: &str = r#"service ops::monitor {
  description "ウェブ — the wide one"
  trigger none
  run {
    run_cmd "touch ran.txt"
    run_cmd "echo ライン one"
  }
}

service never {
  trigger none
  run { run_cmd "touch never.txt" }
}

service cron {
  trigger interval { every 1h }
  run { run_cmd "true" }
}
"#;

#[test]
fn under_a_v1_config_an_unnamed_companion_serves_nothing() {
    // The positive half is in the other legs, so the absence here cannot be vacuous.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let dir = v1::dir_with_config(V1_SERVICES);
    let (out, err, code) = install_example(dir.path());
    assert_eq!(code, Some(0), "{out}{err}");

    let daemon = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        daemon.wait_for_stderr_line(SUPERVISING_BANNER, BUDGET),
        "the daemon never reached its banner"
    );
    // A window several times wider than the one the companion needs to bind and announce.
    std::thread::sleep(Duration::from_secs(2));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(BUDGET);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        stderr.contains("supervising 3 service(s) - Ctrl-C to stop"),
        "with no companion the banner stays byte-identical:\n{stderr}"
    );
    let log = std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default();
    assert!(
        !log.contains("companion"),
        "an installed companion no `plugin` block names was started anyway:\n{log}"
    );
    assert_eq!(
        serving_port(&log),
        None,
        "…and nothing announced a port:\n{log}"
    );
}

#[test]
fn a_clean_drain_stops_the_example_and_frees_its_port() {
    // The daemon closes the companion's
    // stdin, and the companion ends itself **inside the grace** rather than being killed
    // when it expires. The freed port is the second, independent witness — the listener
    // really went, it did not merely stop being narrated.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let (daemon, dir, port) = daemon_serving("port 0\n");
    // A subscriber open across the drain, so the shutdown has something to say goodbye to.
    let (mut sse, _) = Sse::open(port);
    sse.payload(BUDGET);

    daemon.signal(libc::SIGTERM);
    assert_eq!(
        sse.event(BUDGET),
        "shutting-down",
        "an open stream is told the daemon is going, rather than just dropped"
    );
    let out = daemon.reap(BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a clean drain: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("daemon log");
    assert!(
        log.contains(&format!("companion {NAME}: stopped (eof)")),
        "the companion went on the EOF, not on the grace expiring:\n{log}"
    );
    assert!(
        port_closed_within(port, BUDGET),
        "something is still accepting on 127.0.0.1:{port} after the drain"
    );
}

#[test]
fn stdin_eof_exits_zero_and_a_lost_daemon_exits_one() {
    // Two children, two ends, two numbers.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }

    // (a) EOF on stdin is the daemon saying stop. Exit 0, and the port goes with it.
    let mut stopped = Stub::spawn_with(serde_json::json!({"port": "0"}));
    stopped.expect_hello_reply();
    let _wire = stopped.welcome();
    let port = stopped.serving_port();
    stopped.close_stdin();
    assert_eq!(
        stopped.exit_code(BUDGET),
        0,
        "a shutdown must not look like a crash:\n{}",
        stopped.stderr()
    );
    assert!(
        port_closed_within(port, BUDGET),
        "the listener outlived the shutdown"
    );

    // (b) The socket closing underneath it is the daemon going away. Exit 1, with a
    //     sentence — and no traceback — so the restart policy can put it back.
    let mut lost = Stub::spawn_with(serde_json::json!({"port": "0"}));
    lost.expect_hello_reply();
    let wire = lost.welcome();
    lost.serving_port();
    drop(wire);
    assert_eq!(
        lost.exit_code(BUDGET),
        1,
        "a lost daemon is a failure, not a clean stop:\n{}",
        lost.stderr()
    );
    let stderr = lost.stderr();
    assert!(
        stderr.contains("the daemon closed the control socket"),
        "the fault names what happened: {stderr}"
    );
    assert!(
        !stderr.contains("Traceback"),
        "a named sentence, never a traceback: {stderr}"
    );
}

#[test]
fn a_rejected_or_skewed_handshake_exits_with_a_named_sentence() {
    // Every way the start can go wrong is one sentence and exit 1 — a
    // refusal carried verbatim, a skew naming both versions, and the two settings faults a
    // config can produce. None of them is a traceback.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }

    // A reject is printed as the daemon wrote it.
    let refusal = "this endpoint is password-gated and your hello carried none";
    let mut rejected = Stub::spawn_with(serde_json::json!({"port": "0"}));
    rejected.expect_hello_reply();
    let _wire = rejected.handshake(serde_json::json!({
        "afkd": "reject", "proto": 1, "message": refusal
    }));
    assert_eq!(rejected.exit_code(BUDGET), 1, "{}", rejected.stderr());
    assert!(
        rejected.stderr().contains(refusal),
        "the daemon's own sentence crosses verbatim: {}",
        rejected.stderr()
    );

    // A welcome at another version names **both** versions: compatibility is equality.
    let mut skewed = Stub::spawn_with(serde_json::json!({"port": "0"}));
    skewed.expect_hello_reply();
    let _wire = skewed.handshake(serde_json::json!({
        "afkd": "welcome", "proto": 2, "daemon": "9.9.9", "auth": "none"
    }));
    assert_eq!(skewed.exit_code(BUDGET), 1, "{}", skewed.stderr());
    let stderr = skewed.stderr();
    assert!(
        stderr.contains("skew") && stderr.contains("v1") && stderr.contains("v2"),
        "a skew names both versions: {stderr}"
    );

    // Two start faults, before the socket is ever dialled.
    let mut junk = Stub::spawn(|_| "this is not json".to_string());
    assert_eq!(junk.exit_code(BUDGET), 1, "{}", junk.stderr());
    assert!(
        junk.stderr().contains("not JSON") && !junk.stderr().contains("Traceback"),
        "a malformed hello is a sentence: {}",
        junk.stderr()
    );

    let mut worded = Stub::spawn_with(serde_json::json!({"port": "eight"}));
    assert_eq!(worded.exit_code(BUDGET), 1, "{}", worded.stderr());
    assert!(
        worded.stderr().contains("`port`") && !worded.stderr().contains("Traceback"),
        "a port that is not an integer is a sentence naming the key: {}",
        worded.stderr()
    );
}

#[test]
fn unknown_frame_types_tags_and_fields_are_all_ignored() {
    // A companion that dies on a
    // newer daemon's frame is the bug. Every junk shape the wire can carry goes past it —
    // and the known frame *after* the junk still folds, so "it survived" is not "it stopped
    // reading".
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let stub = Stub::spawn_with(serde_json::json!({"port": "0", "log_lines": "3"}));
    stub.expect_hello_reply();
    let mut wire = stub.welcome();
    let port = stub.serving_port();

    // A snapshot whose entry carries a field this plugin has never heard of, and whose
    // envelope carries one too — which is the *normal* case, not a hypothetical: a real
    // `ServiceState` ships a dozen more fields than the page reads.
    wire.send(&serde_json::json!({
        "type": "meta", "meta": "snapshot", "uptime_ms": 12, "quantum_flux": true,
        "services": [{
            "name": BUSY, "state": "armed", "trigger_label": "Manual", "group": "ops",
            "icon": "🔹", "confined": false, "busy_ms": 0, "queue": "",
            "orphan": false, "stale": false, "state_ms": 10, "is_poller": false,
            "tokens": 0, "cost": 0.0, "turns": 0, "poisoned": false, "runs_total": 0,
            "a_field_from_a_newer_daemon": {"nested": ["anything", 1, null]}
        }]
    }));
    wire.send(&serde_json::json!({"type": "nosuchtype", "whatever": 1}));
    wire.send(&serde_json::json!({
        "type": "event", "event": "no_such_event", "service": BUSY
    }));
    wire.send(&serde_json::json!({
        "type": "meta", "meta": "host_load", "cpu_pct": 2, "mem_used": 1480065024
    }));
    wire.send(&serde_json::json!({
        "type": "trace", "service": BUSY,
        "event": {"op": "opened", "node": {"id": 1, "kind": "agent", "label": "reviewer"}}
    }));
    wire.send_raw("{ this line is not json at all");
    // …and then a frame it does know, which must still land.
    wire.send(&serde_json::json!({"type": "event", "event": "run_started", "service": BUSY}));

    let view = wait_for_service(port, BUSY, BUDGET, |s| s["state"] == "busy");
    assert_eq!(
        view["state"],
        "busy",
        "the junk stopped the fold: {view:#}\n{}",
        stub.stderr()
    );

    // The in-flight cadence, deterministically: the stub said `run_started` once and will
    // say nothing more, so every millisecond `busy_ms` grows by is the plugin's own
    // monotonic clock advancing the stamp — which is the whole rule for a relative,
    // daemon-measured duration.
    let before = view["busy_ms"].as_u64().expect("a busy elapsed");
    std::thread::sleep(Duration::from_millis(400));
    let after = service_view(&state(port), BUSY)["busy_ms"]
        .as_u64()
        .expect("still busy");
    assert!(
        after >= before + 300,
        "the run's elapsed is stamped and advanced, not echoed: {before}ms -> {after}ms"
    );
    assert!(
        !stub.stderr().contains("Traceback"),
        "…and nothing raised on the way: {}",
        stub.stderr()
    );

    // The log ring is bounded by the `log_lines` the settings asked for, at any count.
    for n in 0..5 {
        wire.send(&serde_json::json!({
            "type": "log", "service": BUSY, "stream": "stdout",
            "line": format!("[{BUSY}] ライン {n} — a long line kept whole by the ring"),
            "node": 1
        }));
    }
    let view = wait_for_service(port, BUSY, BUDGET, |s| {
        s["log"].as_array().is_some_and(|ring| ring.len() == 3)
    });
    let ring = view["log"].as_array().expect("a ring");
    assert_eq!(ring.len(), 3, "`log_lines 3` bounds the ring: {view:#}");
    assert!(
        ring[2]["line"]
            .as_str()
            .unwrap_or_default()
            .contains("ライン 4"),
        "…keeping the newest lines, whole: {view:#}"
    );
}

#[test]
fn state_before_the_snapshot_is_valid_json() {
    // The page must have an answer for the window between the welcome and the first
    // snapshot — a real one, since a daemon with nothing to report can hold it open for as
    // long as it likes. Valid JSON with an empty board, never a traceback and never a 500.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the example is python");
        return;
    }
    let stub = Stub::spawn_with(serde_json::json!({"port": "0"}));
    stub.expect_hello_reply();
    let _wire = stub.welcome();
    let port = stub.serving_port();

    let board = state(port);
    assert_eq!(
        board["seeded"], false,
        "nothing has been seeded yet: {board:#}"
    );
    assert_eq!(
        board["services"].as_array().map(Vec::len),
        Some(0),
        "…and the board is empty rather than absent: {board:#}"
    );
    // The page itself is servable in that window too — it is what asks for `/state`.
    let (status, page) = get(port, "/");
    assert_eq!(status, 200, "GET / before the snapshot: {page}");

    // …and a route that does not exist is a sentence, not a stack.
    let (status, body) = get(port, "/nope");
    assert_eq!(status, 404, "GET /nope: {body}");
    assert!(body.contains("/state"), "the 404 names the routes: {body}");
}

#[test]
fn an_empty_settings_file_validates_and_comes_up_on_the_default_port() {
    // `validate` is the config half — an empty settings file is legal (nothing in the
    // manifest is `required`) and an undeclared key is a named fault, not a silent shrug.
    // The runtime half is the claim that makes the empty file *worth* allowing: the
    // companion still comes up, on the default the program owns.
    let dir = config_with_settings("");
    let (out, err, code) = install_example(dir.path());
    assert_eq!(code, Some(0), "{out}{err}");

    let empty = run_subcommand(dir.path(), "validate");
    assert_eq!(
        empty.status.code(),
        Some(0),
        "an empty settings file must validate: {}{}",
        String::from_utf8_lossy(&empty.stdout),
        String::from_utf8_lossy(&empty.stderr)
    );

    write_settings(dir.path(), "prot 8770\n");
    let typo = run_subcommand(dir.path(), "validate");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&typo.stdout),
        String::from_utf8_lossy(&typo.stderr)
    );
    assert_eq!(
        typo.status.code(),
        Some(1),
        "an undeclared key is a fault: {said}"
    );
    assert!(
        said.contains("unknown setting \"prot\" for plugin @examples/web_ui")
            && said.contains("hint: did you mean \"port\"?"),
        "…which names the key and the one it meant: {said}"
    );

    // The runtime half needs the default port free, which is the one thing this leg cannot
    // arrange — the whole criterion is that an *unwritten* key still comes up.
    if !python3_available() {
        eprintln!("skipping the runtime half: python3 is not on PATH");
        return;
    }
    if TcpStream::connect(("127.0.0.1", 8770)).is_ok() {
        eprintln!("skipping the runtime half: 127.0.0.1:8770 is already in use");
        return;
    }
    let stub = Stub::spawn_with(serde_json::json!({}));
    stub.expect_hello_reply();
    let _wire = stub.welcome();
    assert_eq!(
        stub.serving_port(),
        8770,
        "an empty settings file comes up on the program's own default:\n{}",
        stub.stderr()
    );
}
