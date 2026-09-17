//! The daemon's own always-on transcript: `~/.local/state/afkd/daemon.log`, rotated on each start
//! (ADR-0065).
//!
//! Everything that happens *outside* a run — the daemon starting, what loaded, which
//! services armed, the socket binding, signals, config reloads, daemon-level service
//! lifecycle, control commands, client attach/detach, and **above all the exit** — is
//! recorded here, so a daemon that dies overnight leaves evidence of why. Per-run detail
//! stays in the per-run `run.log` (ADR-0050); this file is the process's own story.
//!
//! It rides the existing [`LogSink`] seam rather than a new logging framework: each event
//! is one line through a [`FileSink`] wrapped by the format the `--log-format` flag chose —
//! [`StampingSink`] (`console`, the `yymmdd hh:mm:ss.sss` stamp) or [`JsonSink`] (`json`,
//! one `{"ts","service":"afkd","stream","message"}` object per line). That is the rule this
//! settles: **afkd's own records honor `--log-format`; child output is passed through
//! as-is** (which is why `run.log` keeps ignoring the flag — it is verbatim agent/command
//! stdout, not a record stream).
//!
//! Each formatted record is **teed** to two byte destinations (ADR-0065): `daemon.log`
//! **and** real stdout, so the daemon's story also reaches the journal — where systemd's
//! retention and rotation outlive `daemon.log`'s own two-life rotation (the current life
//! and one `.old`, discarded on the next start). The tee sits *below* the formatter, so a
//! journal line and a file line are byte-identical after `--log-format` framing.
//!
//! Best-effort throughout, matching the status-file / control-socket posture, and the tee
//! only *improves* it: an unwritable state dir degrades the **file** branch to absent, but
//! the record still reaches stdout, so the daemon's story is no longer lost — never
//! faulting the run. Only a wholly unresolvable home (no `$AFKD_HOME`/`$HOME`, so there is
//! nowhere even to anchor stdout's meaning) leaves a permanent no-op log
//! ([`disabled`](DaemonLog::disabled)). A single writer (the run holds the per-home lock),
//! so no cross-process contention.

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use afkd_engine::log::{stdio_sink, JsonSink, LogSink, LogStream, StampingSink};
use afkd_engine::logclock::LogClock;

use crate::paths::{DAEMON_LOG_FILENAME, DAEMON_LOG_OLD_FILENAME};
use crate::LogFormat;

/// The daemon log's byte destination: the open `daemon.log` behind a mutex, so the one
/// shared `Arc<DaemonLog>` can be written from every daemon thread. A [`LogSink`] so it
/// composes under a [`StampingSink`]/[`JsonSink`] like any other destination; the stream
/// distinction is not recorded (the daemon log is one interleaved transcript). Mirrors
/// engine's private `RunFile`, kept app-side since this file lives here.
struct FileSink(Mutex<Box<dyn Write + Send>>);

impl LogSink for FileSink {
    fn write_line(&self, _stream: LogStream, line: &[u8]) {
        // Best-effort — a poisoned lock or a write/flush error drops the line, never
        // faults the daemon. Flushed per line so the transcript is on disk the instant it
        // is emitted (the daemon may be killed between events).
        if let Ok(mut writer) = self.0.lock() {
            let _ = writer.write_all(line);
            let _ = writer.flush();
        }
    }
}

/// The daemon log's fan-out (ADR-0065): each already-formatted record goes to the journal
/// (real stdout) **and** to `daemon.log`, byte-for-byte the same bytes on both branches.
/// It sits *below* the [`StampingSink`]/[`JsonSink`] formatter, so the framing is applied
/// once and the two branches never drift.
///
/// Unlike engine's [`RunFileTee`](afkd_engine::log::RunFileTee) — which tees *different*
/// framing (its file half owns an inner `StampingSink`) and re-points its file per run —
/// both branches here carry the identical `line` and the file handle is fixed for the
/// process's life. Best-effort: the inner sinks never block or panic, and the file branch
/// is simply absent when the state dir could not be opened (then the record still reaches
/// stdout).
struct DaemonTee {
    /// The journal branch: real stdout (`stdio_sink`), where systemd captures the record.
    journal: Arc<dyn LogSink>,
    /// The file branch: the rotated `daemon.log`, or `None` on a best-effort file degrade.
    file: Option<Arc<dyn LogSink>>,
}

impl LogSink for DaemonTee {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // The journal first — the durable branch (systemd retention), mirroring
        // `RunFileTee`'s primary-first order — then the file copy if one is open.
        self.journal.write_line(stream, line);
        if let Some(file) = &self.file {
            file.write_line(stream, line);
        }
    }
}

/// The daemon log (ADR-0065): a format-appropriate sink teeing every record to the journal
/// (stdout) and, when open, `daemon.log`; or `None` when the home is wholly unresolvable
/// (then every method is a silent no-op).
pub(crate) struct DaemonLog {
    /// The sink each event is written through, or `None` on a best-effort degrade (only an
    /// unresolvable home; a mere file fault still tees to stdout).
    sink: Option<Arc<dyn LogSink>>,
}

impl DaemonLog {
    /// Rotate `<home>/daemon.log` to `daemon.log.old`, open a fresh one, and build the
    /// `--log-format`-appropriate sink teeing every record to the journal (stdout) **and**
    /// that file. A filesystem fault degrades the *file* branch to absent (stdout-only),
    /// not the whole log, so the daemon's story still reaches the journal.
    pub(crate) fn start(home: &Path, format: LogFormat, clock: Arc<dyn LogClock>) -> Self {
        let file =
            Self::open(home).map(|file| Arc::new(FileSink(Mutex::new(file))) as Arc<dyn LogSink>);
        Self::over(file, stdio_sink(), format, clock)
    }

    /// Build a live log over an explicit `(file, journal)` destination pair: wrap them in
    /// the [`DaemonTee`], then the `--log-format`-appropriate formatter above the fan-out,
    /// so both branches receive the identical formatted line. What each branch then *writes*
    /// can differ under `Console`: the journal branch ends at a [`StdioSink`], which renders
    /// the line as printable cells, while the file branch keeps the raw bytes — the file is
    /// the forensic copy, the terminal the one that must be safe. Under `Json` the two stay
    /// byte-identical, because a JSON record already escapes everything the console sink
    /// would drop (`engine::log`'s `sanitizing_a_json_record_is_a_no_op`). The seam that lets tests
    /// inject fake byte destinations and assert the fan-out without capturing process
    /// stdout.
    fn over(
        file: Option<Arc<dyn LogSink>>,
        journal: Arc<dyn LogSink>,
        format: LogFormat,
        clock: Arc<dyn LogClock>,
    ) -> Self {
        let dest: Arc<dyn LogSink> = Arc::new(DaemonTee { journal, file });
        let sink = match format {
            LogFormat::Console => Arc::new(StampingSink::new(clock, dest)) as Arc<dyn LogSink>,
            LogFormat::Json => {
                Arc::new(JsonSink::with_sink("afkd", clock, dest)) as Arc<dyn LogSink>
            }
        };
        Self { sink: Some(sink) }
    }

    /// A permanently no-op daemon log — the degrade when the home cannot be resolved at
    /// all (no `$AFKD_HOME`/`$HOME`), so there is nowhere to anchor the file. Every method
    /// is a silent no-op, matching the best-effort posture.
    pub(crate) fn disabled() -> Self {
        Self { sink: None }
    }

    /// Rotate the current log to `.old` and open a fresh, truncated `daemon.log`, returning
    /// its writer — or `None` on any fault (the home is unwritable / cannot be created).
    /// A missing current log makes the rotate a no-op; an existing `.old` is overwritten.
    fn open(home: &Path) -> Option<Box<dyn Write + Send>> {
        // The home is normally already present (the run lock lives here), but create it
        // best-effort so a first start still logs.
        let _ = fs::create_dir_all(home);
        let current = home.join(DAEMON_LOG_FILENAME);
        // Rotate this life's predecessor aside (ignore a missing source — the first ever
        // start has no previous log).
        let _ = fs::rename(&current, home.join(DAEMON_LOG_OLD_FILENAME));
        fs::File::create(&current)
            .ok()
            .map(|f| Box::new(f) as Box<dyn Write + Send>)
    }

    /// The one emit primitive: write `msg` as a single line through the sink (no-op when
    /// the log degraded to `None`). The sink supplies the framing — the `yymmdd
    /// hh:mm:ss.sss` stamp (console) or the JSON record (json).
    fn event(&self, msg: &str) {
        if let Some(sink) = &self.sink {
            sink.write_line(LogStream::Stdout, format!("{msg}\n").as_bytes());
        }
    }

    /// The daemon started: its version, pid, and the config path it loaded.
    pub(crate) fn started(&self, version: &str, pid: u32, config_path: &Path) {
        self.event(&format!(
            "started: version={version} pid={pid} config={}",
            config_path.display()
        ));
    }

    /// What loaded: the services that armed at boot and those left parked (autostart off).
    pub(crate) fn loaded(&self, armed: &[&str], parked: &[&str]) {
        self.event(&format!(
            "loaded: armed={} parked={}",
            join_or_none(armed),
            join_or_none(parked)
        ));
    }

    /// The control socket bound at `path` (`afkd top` can attach).
    pub(crate) fn socket_bound(&self, path: &Path) {
        self.event(&format!("socket bound: path={}", path.display()));
    }

    /// The optional TCP endpoint bound at `addr`, and whether it is `open` — i.e. the
    /// `bind` block opted out of its password with `password none` (ADR-0060 §6
    /// amendment) and anyone who can reach the address can attach. The machine-readable
    /// half of the startup narration, so the operator record says which of the two an
    /// endpoint was.
    pub(crate) fn tcp_bound(&self, addr: SocketAddr, open: bool) {
        self.event(&format!(
            "tcp endpoint bound: addr={addr} auth={}",
            if open { "open" } else { "password" }
        ));
    }

    /// The control socket could not be bound (degraded to no socket) — `afkd top` cannot
    /// attach.
    pub(crate) fn socket_unavailable(&self, err: &str) {
        self.event(&format!("socket unavailable: {err}"));
    }

    /// A shutdown/reload signal arrived, named (`SIGINT`/`SIGTERM`/`SIGHUP`).
    pub(crate) fn signal(&self, name: &str) {
        self.event(&format!("signal: {name}"));
    }

    /// A config reload's outcome (the same text the operator sees on stderr).
    pub(crate) fn reload(&self, msg: &str) {
        self.event(&format!("reload: {msg}"));
    }

    /// A daemon-level service lifecycle transition: `verb` is
    /// armed/stopped/crashed/error/queued, with an optional `detail` (the crash/error
    /// reason, or the lane a `queued` service is parked on). `queued` is the one
    /// per-**beat** verb here — outside ADR-0065's daemon-level capture set, and
    /// deliberately: "why did this service do nothing for ten minutes" is exactly what the
    /// transcript is read to answer, and only a genuinely contended lane ever emits it.
    /// Its close is silent: a line every time a lane frees would be noise, and the one
    /// above already named the wait.
    pub(crate) fn service(&self, name: &str, verb: &str, detail: Option<&str>) {
        match detail {
            Some(detail) => self.event(&format!("service {name}: {verb} ({detail})")),
            None => self.event(&format!("service {name}: {verb}")),
        }
    }

    /// A companion plugin's lifecycle, and its own output. `verb` is
    /// started/stopped/restarting/exited/parked/`start failed`/`not started` for the
    /// lifecycle half, and `out`/`err` for a line the child wrote — one verb for both,
    /// because a companion has no service and this log **is** its sink (ADR-0082 §7).
    pub(crate) fn companion(&self, name: &str, verb: &str, detail: Option<&str>) {
        match detail {
            Some(detail) => self.event(&format!("companion {name}: {verb} ({detail})")),
            None => self.event(&format!("companion {name}: {verb}")),
        }
    }

    /// A client attach/detach/refusal on the control socket. `id` is the registered client
    /// id when known (a refusal happens pre-registration, so it carries `None`).
    pub(crate) fn client(&self, id: Option<u64>, verb: &str, detail: Option<&str>) {
        let who = match id {
            Some(id) => format!("client #{id}"),
            None => "client".to_string(),
        };
        match detail {
            Some(detail) => self.event(&format!("{who}: {verb} ({detail})")),
            None => self.event(&format!("{who}: {verb}")),
        }
    }

    /// The health of an inbound accept loop: `endpoint` is the loop (`uds`/`tcp`), `verb` is
    /// deferred/recovered/stopped/dropped, `detail` the OS error behind it. Edge-triggered
    /// at the call site (one `deferred` per run of transient errors, one `recovered` when it
    /// clears), so an fd storm cannot flood the transcript.
    pub(crate) fn accept(&self, endpoint: &str, verb: &str, detail: Option<&str>) {
        match detail {
            Some(detail) => self.event(&format!("accept {endpoint}: {verb} ({detail})")),
            None => self.event(&format!("accept {endpoint}: {verb}")),
        }
    }

    /// A control command acted on, naming the client that sent it (ADR-0065 §"which client
    /// sent them").
    pub(crate) fn control(&self, client_id: u64, command: &str) {
        self.event(&format!("control from client #{client_id}: {command}"));
    }

    /// A control command acted on that **no client sent**: a service body ran an
    /// `afkd_queue` step (ADR-0052 §11). The [`control`](Self::control) twin for the one
    /// control verb with a service behind it instead of a connection — a lane that is
    /// mysteriously narrow the next morning must be explicable, and "a service body did
    /// it" is the answer that is hardest to guess and cheapest to log.
    pub(crate) fn control_from_service(&self, service: &str, command: &str) {
        self.event(&format!("control from service {service}: {command}"));
    }

    /// The exit, always: the drain's reason and the process exit code. The headline record
    /// — "the daemon exited and left nothing behind" is the failure this file exists to
    /// make impossible.
    pub(crate) fn exit(&self, reason: &str, code: u8) {
        self.event(&format!("exited: reason={reason} code={code}"));
    }

    /// A cgroup straggler SIGKILLed at final exit (ADR-0058): a process still pinned in
    /// the daemon's own cgroup after every drain completed (a leaked e2e test daemon, a
    /// watchdog-orphaned tool). Logged so a leak is visible in the transcript rather than
    /// vanishing silently at the moment it would otherwise have stalled the next restart.
    pub(crate) fn swept(&self, pid: i32) {
        self.event(&format!("swept cgroup straggler at exit: pid={pid}"));
    }

    /// A panic reached the hook: its formatted message (a panicking daemon must not die
    /// silently).
    pub(crate) fn panic(&self, info: &str) {
        self.event(&format!("panic: {info}"));
    }
}

/// Comma-join `names`, or `(none)` when empty — a stable rendering for the armed/parked
/// lists that stays greppable in both the console and JSON forms.
fn join_or_none(names: &[&str]) -> String {
    if names.is_empty() {
        "(none)".to_string()
    } else {
        names.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::logclock::StampTime;
    use afkd_engine::testutil::RecordingSink;

    /// A fixed [`LogClock`] so the console stamp is deterministic (mirrors engine's).
    struct FixedClock(StampTime);

    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }

    fn fixed() -> Arc<dyn LogClock> {
        Arc::new(FixedClock(StampTime {
            year: 2026,
            month: 6,
            day: 26,
            hour: 17,
            minute: 42,
            second: 9,
            millis: 123,
        }))
    }

    /// The current `daemon.log`'s single line (panics if the file is missing/blank).
    fn read_log(home: &Path) -> String {
        fs::read_to_string(home.join(DAEMON_LOG_FILENAME)).expect("the log exists")
    }

    #[test]
    fn rotate_moves_an_existing_log_to_old() {
        // A pre-existing `daemon.log` is rotated to `daemon.log.old` on start, and the new
        // life begins in a fresh (empty-until-first-event) `daemon.log`.
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(DAEMON_LOG_FILENAME), b"previous life\n").unwrap();

        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        // The old life is preserved verbatim under `.old`.
        assert_eq!(
            fs::read_to_string(home.path().join(DAEMON_LOG_OLD_FILENAME)).unwrap(),
            "previous life\n"
        );
        // The current log is fresh (no stale bytes).
        assert_eq!(read_log(home.path()), "");
        // A new event lands in the fresh current log, not the old one.
        log.event("fresh");
        assert!(read_log(home.path()).contains("fresh"));
        assert_eq!(
            fs::read_to_string(home.path().join(DAEMON_LOG_OLD_FILENAME)).unwrap(),
            "previous life\n"
        );
    }

    #[test]
    fn console_event_is_stamped() {
        // Console format reuses `StampingSink` verbatim: `yymmdd hh:mm:ss.sss <message>`.
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        log.event("hi");
        assert_eq!(read_log(home.path()), "260626 17:42:09.123 hi\n");
    }

    #[test]
    fn json_event_is_an_afkd_record() {
        // JSON format governs the file too (ADR-0065): each line is the four-field record
        // pinned to `service:"afkd"`.
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Json, fixed());
        log.event("hi");
        assert_eq!(
            read_log(home.path()),
            "{\"ts\":\"2026-06-26T17:42:09.123\",\"service\":\"afkd\",\
             \"stream\":\"stdout\",\"message\":\"hi\"}\n"
        );
    }

    #[test]
    fn exit_line_names_reason_and_code() {
        // The headline: every exit records a reason and an exit code.
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        log.exit("graceful", 0);
        assert!(read_log(home.path()).contains("exited: reason=graceful code=0"));
    }

    #[test]
    fn panic_line_is_recorded() {
        // A panic leaves a `panic:` record (the hook install is effectful/excluded, but
        // the record method is proven).
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        log.panic("panicked at src/x.rs: boom");
        assert!(read_log(home.path()).contains("panic: panicked at src/x.rs: boom"));
    }

    #[test]
    fn typed_wrappers_render_their_events() {
        // The typed wrappers each delegate to `event` with stable wording (spot-check the
        // capture set beyond exit/panic).
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        log.started("1.2.3", 4242, Path::new("/home/u/.config/afkd/afkd.conf"));
        log.loaded(&["web", "worker"], &["idle"]);
        log.socket_bound(Path::new("/home/u/.local/state/afkd/sock"));
        log.tcp_bound("198.51.100.4:7777".parse().unwrap(), true);
        log.tcp_bound("127.0.0.1:8787".parse().unwrap(), false);
        log.signal("SIGTERM");
        log.reload("Config reloaded - no changes");
        log.service("web", "crashed", Some("exit 1"));
        log.client(Some(7), "attached", Some("none"));
        log.client(None, "refused", Some("expected a hello handshake"));
        log.control(7, "reload");
        // The accept-loop health line, in all four verbs and both detail forms.
        log.accept("uds", "deferred", Some("Too many open files (os error 24)"));
        log.accept("uds", "recovered", Some("64 accepts deferred"));
        log.accept("uds", "dropped", Some("cannot spawn a handler thread"));
        log.accept("tcp", "stopped", Some("Bad file descriptor (os error 9)"));
        log.accept("tcp", "recovered", None);
        let body = read_log(home.path());
        assert!(
            body.contains("started: version=1.2.3 pid=4242 config=/home/u/.config/afkd/afkd.conf")
        );
        assert!(body.contains("loaded: armed=web,worker parked=idle"));
        assert!(body.contains("socket bound: path=/home/u/.local/state/afkd/sock"));
        // ADR-0060 §6 amendment: the record distinguishes an opted-out endpoint from a
        // gated one, so the operator log says which of the two was bound.
        assert!(body.contains("tcp endpoint bound: addr=198.51.100.4:7777 auth=open"));
        assert!(body.contains("tcp endpoint bound: addr=127.0.0.1:8787 auth=password"));
        assert!(body.contains("signal: SIGTERM"));
        assert!(body.contains("reload: Config reloaded - no changes"));
        assert!(body.contains("service web: crashed (exit 1)"));
        assert!(body.contains("client #7: attached (none)"));
        assert!(body.contains("client: refused (expected a hello handshake)"));
        assert!(body.contains("control from client #7: reload"));
        assert!(body.contains("accept uds: deferred (Too many open files (os error 24))"));
        assert!(body.contains("accept uds: recovered (64 accepts deferred)"));
        assert!(body.contains("accept uds: dropped (cannot spawn a handler thread)"));
        assert!(body.contains("accept tcp: stopped (Bad file descriptor (os error 9))"));
        assert!(body.contains("accept tcp: recovered\n"));
    }

    #[test]
    fn empty_armed_or_parked_render_as_none() {
        // A boot with nothing armed (or nothing parked) reads `(none)`, not a blank.
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        log.loaded(&[], &["a"]);
        assert!(read_log(home.path()).contains("loaded: armed=(none) parked=a"));
    }

    #[test]
    fn both_branches_match_under_console_and_json() {
        // The formatter sits above the fan-out, so whichever `--log-format` is
        // installed the framing is applied once and both branches — `daemon.log` and the
        // journal — carry the byte-identical line: the console stamp, the `service:"afkd"`
        // record.
        for (format, expected) in [
            (LogFormat::Console, "260626 17:42:09.123 hi\n".to_string()),
            (
                LogFormat::Json,
                "{\"ts\":\"2026-06-26T17:42:09.123\",\"service\":\"afkd\",\
                 \"stream\":\"stdout\",\"message\":\"hi\"}\n"
                    .to_string(),
            ),
        ] {
            let file = RecordingSink::shared();
            let journal = RecordingSink::shared();
            let log = DaemonLog::over(
                Some(Arc::clone(&file) as Arc<dyn LogSink>),
                Arc::clone(&journal) as Arc<dyn LogSink>,
                format,
                fixed(),
            );
            log.event("hi");
            assert_eq!(file.text(), expected);
            assert_eq!(journal.text(), expected);
        }
    }

    #[test]
    fn an_unwritable_home_degrades_to_stdout_only() {
        // With no file branch (an unwritable state dir), the record still reaches the
        // journal and nothing panics — the tee *improves* the best-effort posture.
        let journal = RecordingSink::shared();
        let log = DaemonLog::over(
            None,
            Arc::clone(&journal) as Arc<dyn LogSink>,
            LogFormat::Console,
            fixed(),
        );
        log.event("kept");
        log.exit("graceful", 0);
        assert!(journal.text().contains("kept"));
        assert!(journal.text().contains("exited: reason=graceful code=0"));
    }

    #[test]
    fn a_file_home_leaves_the_file_branch_absent() {
        let base = tempfile::tempdir().unwrap();
        let not_a_dir = base.path().join("home-is-a-file");
        fs::write(&not_a_dir, b"x").unwrap();
        assert!(DaemonLog::open(&not_a_dir).is_none());
        let log = DaemonLog::start(&not_a_dir, LogFormat::Console, fixed());
        log.event("kept");
        log.exit("graceful", 0);
        // Nothing was created under the bogus home path (it is still a plain file).
        assert!(not_a_dir.is_file());
    }
}
