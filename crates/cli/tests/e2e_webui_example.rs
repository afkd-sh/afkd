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
//! Every blocking read is bounded by a deadline or a socket timeout: a frame that never
//! arrives must **fail**, not hang. No network anywhere — the only sockets are the daemon's
//! own and a loopback listener the example binds.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;
use tempfile::TempDir;

mod common;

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
                .push(name.to_owned());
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
const SERVICES: &str = r#"import "core"; import "service:interval"; import "service:manual"
never :: service(manual) {
  on_run proc(run: core.Run) {
    $ touch never.txt
  }
}

cron :: service(interval) {
  every 1h

  on_run proc(run: core.Run) {
    $ true
  }
}
"#;

/// The `ops` package, holding the busy service. It is **packaged and wide-glyph on
/// purpose**: its name has to survive the JSON model, a `POST /command` round trip and the
/// daemon's own `[name]`-prefixed log lines, its description and output carry wide text,
/// and its `group` is a prefix of its own qualified name — the shape that makes a naive page
/// print the package twice.
const OPS: &str = r#"import "core"; import "service:manual"
monitor :: service(manual) {
  description "ウェブ — the wide one"

  on_run proc(run: core.Run) {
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

/// Installs the shipped example into `home` through the real verb.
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

/// Polls the daemon log until it holds `needle`, up to `budget`, returning what it holds.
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

/// Starts a headless daemon over the home [`config_with_settings`] seeds with `settings`, with
/// the example installed, and waits for the page it serves. Returns the daemon, its `$HOME`,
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
    (status, body.to_owned())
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

/// The lines of a service view's log ring, oldest first, or none when it holds no ring.
fn log_lines(view: &serde_json::Value) -> Vec<String> {
    view["log"].as_array().map_or_else(Vec::new, |ring| {
        ring.iter()
            .map(|entry| entry["line"].as_str().unwrap_or_default().to_owned())
            .collect()
    })
}

/// Polls `/state` until `pred` holds over `name`'s view, up to `budget`.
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

// --- the event stream ---------------------------------------------------------------

/// `GET /events`, held open on a socket with a read deadline.
struct Sse {
    reader: BufReader<TcpStream>,
}

impl Sse {
    /// Opens the stream and consumes its headers, returning them alongside.
    fn open(port: u16) -> (Self, Vec<String>) {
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
            headers.push(line.trim().to_owned());
        }
        (Self { reader }, headers)
    }

    /// The next line, or `None` once `deadline` passes or the stream ends.
    fn line(&mut self, deadline: Instant) -> Option<String> {
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => return Some(line.trim_end().to_owned()),
                // A quiet stream is not a dead one: the read timeout is short so the
                // deadline, not the socket, decides when this leg gives up.
                Err(_) if Instant::now() < deadline => {}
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
}

// --- the legs --------------------------------------------------------------------------

#[test]
fn the_daemon_runs_the_example_and_its_page_lists_the_services() {
    // The port comes from the program's own settings: the settings file says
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
    let echoed = "[ops.monitor] [echo] ライン one";
    let view = wait_for_service(port, BUSY, BUDGET, |s| {
        log_lines(s).iter().any(|line| line.contains(echoed))
    });
    let ring = log_lines(&view);
    assert!(
        ring.iter().any(|line| line.contains(echoed)),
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
    // The page streams new events in without a refresh. The stream is held open on one
    // socket and the run is posted on another, so the payload that arrives is a **push**.
    // It cannot pass vacuously on the daemon's once-a-second host-load traffic: only a fold
    // that moved the model bumps the revision the stream waits on.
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
