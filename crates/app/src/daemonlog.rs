//! The daemon's own always-on transcript, `daemon.log`, rotated on each start: everything
//! outside a run, above all the exit, so a daemon that dies overnight leaves evidence. Each
//! record rides the [`LogSink`] seam, formatted by `--log-format` (afkd's own records honor
//! the flag; child output in `run.log` never does), then teed byte for byte to stdout for the
//! journal, whose retention outlives the file's two lives. Best-effort: an unwritable state
//! dir loses only the file branch, and only an unresolvable home disables the log. Each record
//! that says something went wrong is also handed to the hook a daemon sets
//! ([`DaemonLog::on_error`]), so a joined machine reports it.

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, TryLockError};

use afkd_engine::log::{stdio_sink, JsonSink, LogSink, LogStream, StampingSink};
use afkd_engine::logclock::LogClock;
use afkd_engine::sync::lock;
use afkd_wire::paths::{DAEMON_LOG_FILENAME, DAEMON_LOG_OLD_FILENAME};

use crate::LogFormat;

/// The `daemon.log` destination behind a mutex, writable from every daemon thread. The
/// stream is not recorded: it is one interleaved transcript. A panicking thread never waits on
/// the writer, so the panic hook's record cannot block on a guard its own thread holds.
struct FileSink(Mutex<Box<dyn Write + Send>>);

impl LogSink for FileSink {
    fn write_line(&self, _stream: LogStream, line: &[u8]) {
        // A panic hook runs before unwinding, so a panic inside a write still holds the guard:
        // skip a held writer rather than wait on it, and leave the record to the journal.
        let mut writer = if std::thread::panicking() {
            match self.0.try_lock() {
                Ok(writer) => writer,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => return,
            }
        } else {
            lock(&self.0)
        };
        // Best-effort; flushed per line, since the daemon may be killed between events.
        let _ = writer.write_all(line);
        let _ = writer.flush();
    }
}

/// The fan-out below the formatter: each formatted record goes to the journal and to
/// `daemon.log`, so the two never drift. Unlike the engine's `RunFileTee`, both branches carry
/// the identical line and the file is fixed for the process's life.
struct DaemonTee {
    /// The journal branch, real stdout.
    journal: Arc<dyn LogSink>,
    /// The file branch, or `None` when the file could not be opened.
    file: Option<Arc<dyn LogSink>>,
}

impl LogSink for DaemonTee {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // The journal first: the durable branch.
        self.journal.write_line(stream, line);
        if let Some(file) = &self.file {
            file.write_line(stream, line);
        }
    }
}

/// What a daemon is told of each error its log records: the record's text.
type ErrorHook = Box<dyn Fn(&str) + Send + Sync>;

/// The daemon log, or a silent no-op when the home is wholly unresolvable.
pub(crate) struct DaemonLog {
    /// The sink every event goes through; `None` only for an unresolvable home.
    sink: Option<Arc<dyn LogSink>>,
    /// Told each error the log records, once a daemon sets it, whether or not the log writes.
    errors: OnceLock<ErrorHook>,
}

impl DaemonLog {
    /// Rotates `daemon.log` to `daemon.log.old`, opens a fresh one, and tees every record to it
    /// and the journal. A file fault leaves the journal branch alone.
    pub(crate) fn start(home: &Path, format: LogFormat, clock: Arc<dyn LogClock>) -> Self {
        let file =
            Self::open(home).map(|file| Arc::new(FileSink(Mutex::new(file))) as Arc<dyn LogSink>);
        Self::over(file, stdio_sink(), format, clock)
    }

    /// A live log over an explicit `(file, journal)` pair, the formatter above the fan-out.
    /// Under `Console` the journal's [`StdioSink`](afkd_engine::log::StdioSink) renders printable
    /// cells while the file keeps the raw bytes, the forensic copy; under `Json` they stay
    /// identical, since a JSON record already escapes everything. Tests inject fake destinations
    /// here.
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
        Self {
            sink: Some(sink),
            errors: OnceLock::new(),
        }
    }

    /// A permanently no-op log, for a home that cannot be resolved.
    pub(crate) fn disabled() -> Self {
        Self {
            sink: None,
            errors: OnceLock::new(),
        }
    }

    /// Hands `hook` the text of each record from now on that says something went wrong: a
    /// service's error, abandon, failed spawn, stalled pool or retire that did not settle, a
    /// companion that exited, did not start or parked, an accept loop that stopped or dropped a
    /// connection, a socket that could not bind, and a panic. The first hook holds for the log's
    /// life.
    pub(crate) fn on_error(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.errors.set(Box::new(hook));
    }

    /// Rotates the current log to `.old` and opens a fresh one, or `None` on any fault.
    fn open(home: &Path) -> Option<Box<dyn Write + Send>> {
        // Created best-effort, so a first start still logs.
        let _ = fs::create_dir_all(home);
        let current = home.join(DAEMON_LOG_FILENAME);
        // The first start ever has no predecessor to rotate.
        let _ = fs::rename(&current, home.join(DAEMON_LOG_OLD_FILENAME));
        fs::File::create(&current)
            .ok()
            .map(|f| Box::new(f) as Box<dyn Write + Send>)
    }

    /// Writes `msg` as one line through the sink, which supplies the framing.
    fn event(&self, msg: &str) {
        if let Some(sink) = &self.sink {
            sink.write_line(LogStream::Stdout, format!("{msg}\n").as_bytes());
        }
    }

    /// Writes `msg` as [`event`](Self::event) does, and hands it to the error hook.
    fn error(&self, msg: &str) {
        self.event(msg);
        if let Some(hook) = self.errors.get() {
            hook(msg);
        }
    }

    /// Writes `msg`, a `record` record of `verb`, as an error when [`is_error`] says it is one.
    fn record(&self, record: &str, verb: &str, msg: &str) {
        if is_error(record, verb) {
            self.error(msg);
        } else {
            self.event(msg);
        }
    }

    /// The daemon started: its version, pid, and the config path it loaded.
    pub(crate) fn started(&self, version: &str, pid: u32, config_path: &Path) {
        self.event(&format!(
            "started: version={version} pid={pid} config={}",
            config_path.display()
        ));
    }

    /// A machine joined to `organization` started beside a config in `config_dir`, which it
    /// does not run: written once, at start, so an edit that does nothing has its reason.
    pub(crate) fn files_not_run(&self, organization: &str, config_dir: &Path) {
        self.event(&format!(
            "warning: this machine is joined to {organization}: the config in {} is not run; \
             afkd cloud leave goes back to it",
            config_dir.display()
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

    /// The control socket bound at `path`.
    pub(crate) fn socket_bound(&self, path: &Path) {
        self.event(&format!("socket bound: path={}", path.display()));
    }

    /// The optional TCP endpoint bound at `addr`, and whether it is `open`, opted out of its
    /// password, so the record says which.
    pub(crate) fn tcp_bound(&self, addr: SocketAddr, open: bool) {
        self.event(&format!(
            "tcp endpoint bound: addr={addr} auth={}",
            if open { "open" } else { "password" }
        ));
    }

    /// The control socket could not be bound, so `afkd top` cannot attach.
    pub(crate) fn socket_unavailable(&self, err: &str) {
        self.error(&format!("socket unavailable: {err}"));
    }

    /// What runs are capped with, or why they are not: the start-up verdict.
    pub(crate) fn memory(&self, text: &str) {
        self.event(&format!("memory: {text}"));
    }

    /// A shutdown or reload signal arrived.
    pub(crate) fn signal(&self, name: &str) {
        self.event(&format!("signal: {name}"));
    }

    /// A config reload's outcome, as the operator sees it on stderr.
    pub(crate) fn reload(&self, msg: &str) {
        self.event(&format!("reload: {msg}"));
    }

    /// A daemon-level service transition: armed, stopped, crashed, error or queued, with an
    /// optional detail. `queued` is the one per-beat verb, logged because "why did this do
    /// nothing for ten minutes" is what the transcript is read for; its close is silent.
    pub(crate) fn service(&self, name: &str, verb: &str, detail: Option<&str>) {
        let msg = match detail {
            Some(detail) => format!("service {name}: {verb} ({detail})"),
            None => format!("service {name}: {verb}"),
        };
        self.record("service", verb, &msg);
    }

    /// A companion's lifecycle, and its own output (`out`/`err`): a companion has no service,
    /// so this log is its sink.
    pub(crate) fn companion(&self, name: &str, verb: &str, detail: Option<&str>) {
        let msg = match detail {
            Some(detail) => format!("companion {name}: {verb} ({detail})"),
            None => format!("companion {name}: {verb}"),
        };
        self.record("companion", verb, &msg);
    }

    /// A client attach, detach or refusal; a refusal comes before registration, so no `id`.
    pub(crate) fn client(&self, id: Option<u64>, verb: &str, detail: Option<&str>) {
        let who = match id {
            Some(id) => format!("client #{id}"),
            None => "client".to_owned(),
        };
        match detail {
            Some(detail) => self.event(&format!("{who}: {verb} ({detail})")),
            None => self.event(&format!("{who}: {verb}")),
        }
    }

    /// The health of an accept loop. Edge-triggered by the caller, so an fd storm cannot flood
    /// the transcript.
    pub(crate) fn accept(&self, endpoint: &str, verb: &str, detail: Option<&str>) {
        let msg = match detail {
            Some(detail) => format!("accept {endpoint}: {verb} ({detail})"),
            None => format!("accept {endpoint}: {verb}"),
        };
        self.record("accept", verb, &msg);
    }

    /// A control command acted on, naming the client that sent it.
    pub(crate) fn control(&self, client_id: u64, command: &str) {
        self.event(&format!("control from client #{client_id}: {command}"));
    }

    /// A control command no client sent: a service body's `afkd_queue` step. A lane that is
    /// mysteriously narrow the next morning must be explicable.
    pub(crate) fn control_from_service(&self, service: &str, command: &str) {
        self.event(&format!("control from service {service}: {command}"));
    }

    /// A control command a joined machine's server sent over its link: a queue's capacity, in
    /// the words an operator's command leaves, so a search of the transcript for the lane finds
    /// it too.
    pub(crate) fn control_from_server(&self, command: &str) {
        self.event(&format!("control from the server: {command}"));
    }

    /// The exit, always: the drain's reason and the exit code.
    pub(crate) fn exit(&self, reason: &str, code: u8) {
        self.event(&format!("exited: reason={reason} code={code}"));
    }

    /// A cgroup straggler `SIGKILL`ed at final exit, logged so a leak is visible.
    pub(crate) fn swept(&self, pid: i32) {
        self.event(&format!("swept cgroup straggler at exit: pid={pid}"));
    }

    /// A panic reached the hook.
    pub(crate) fn panic(&self, info: &str) {
        self.error(&format!("panic: {info}"));
    }
}

/// Whether a `record` record of `verb` says something went wrong. The other verbs are a
/// service's, a companion's or an accept loop's normal life: a service's crash is its run's
/// problem, not the daemon's, and a deferred accept is retried and says when it recovered.
fn is_error(record: &str, verb: &str) -> bool {
    matches!(
        (record, verb),
        (
            "service",
            "error" | "abandoned" | "spawn failed" | "pool stopped growing" | "stop did not settle"
        ) | (
            "companion",
            "exited" | "start failed" | "parked" | "not started"
        ) | ("accept", "stopped" | "dropped")
    )
}

/// Comma-joins `names`, or `(none)`, greppable in both forms.
fn join_or_none(names: &[&str]) -> String {
    if names.is_empty() {
        "(none)".to_owned()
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
    fn panic_line_is_recorded() {
        // A panic leaves a `panic:` record (the hook install is effectful/excluded, but
        // the record method is proven).
        let home = tempfile::tempdir().unwrap();
        let log = DaemonLog::start(home.path(), LogFormat::Console, fixed());
        log.panic("panicked at src/x.rs: boom");
        assert!(read_log(home.path()).contains("panic: panicked at src/x.rs: boom"));
    }

    #[test]
    fn both_branches_match_under_console_and_json() {
        // The formatter sits above the fan-out, so whichever `--log-format` is
        // installed the framing is applied once and both branches — `daemon.log` and the
        // journal — carry the byte-identical line: the console stamp, the `service:"afkd"`
        // record.
        for (format, expected) in [
            (LogFormat::Console, "260626 17:42:09.123 hi\n".to_owned()),
            (
                LogFormat::Json,
                "{\"ts\":\"2026-06-26T17:42:09.123\",\"service\":\"afkd\",\
                 \"stream\":\"stdout\",\"message\":\"hi\"}\n"
                    .to_owned(),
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
    fn the_files_not_run_warning_names_the_organization_and_the_directory() {
        let file = RecordingSink::shared();
        let journal = RecordingSink::shared();
        let log = DaemonLog::over(
            Some(Arc::clone(&file) as Arc<dyn LogSink>),
            Arc::clone(&journal) as Arc<dyn LogSink>,
            LogFormat::Console,
            fixed(),
        );
        log.files_not_run("acme", Path::new("/home/ゆき/.config/afkd"));
        let expected = "260626 17:42:09.123 warning: this machine is joined to acme: the config \
                        in /home/ゆき/.config/afkd is not run; afkd cloud leave goes back to it\n";
        assert_eq!(file.text(), expected);
        assert_eq!(journal.text(), expected);
    }

    #[test]
    fn a_home_that_cannot_hold_the_file_leaves_stdout_only() {
        // With no file branch — an unwritable state dir, or a *file* where the dir should
        // be, for which `open` returns `None` and nothing is created under the bogus path —
        // the record still reaches the journal and nothing panics: the tee *improves* the
        // best-effort posture.
        let journal = RecordingSink::shared();
        let log = DaemonLog::over(
            None,
            Arc::clone(&journal) as Arc<dyn LogSink>,
            LogFormat::Console,
            fixed(),
        );
        log.event("kept");
        log.accept("tcp", "recovered", None);
        log.exit("graceful", 0);
        assert!(journal.text().contains("kept"));
        assert!(journal.text().contains("accept tcp: recovered\n"));
        assert!(journal.text().contains("exited: reason=graceful code=0"));

        let base = tempfile::tempdir().unwrap();
        let not_a_dir = base.path().join("home-is-a-file");
        fs::write(&not_a_dir, b"x").unwrap();
        assert!(DaemonLog::open(&not_a_dir).is_none());
        let log = DaemonLog::start(&not_a_dir, LogFormat::Console, fixed());
        log.event("kept");
        log.exit("graceful", 0);
        assert!(not_a_dir.is_file(), "still a plain file");
    }

    #[test]
    fn each_error_record_reaches_the_hook_with_the_text_it_logs_and_no_other_record_does() {
        let journal = RecordingSink::shared();
        let log = DaemonLog::over(
            None,
            Arc::clone(&journal) as Arc<dyn LogSink>,
            LogFormat::Console,
            fixed(),
        );
        let told = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let told = Arc::clone(&told);
            log.on_error(move |text| lock(&told).push(text.to_owned()));
        }
        let errors = [
            ("service", "error", "board unreachable — 失败"),
            ("service", "abandoned", "init failed"),
            ("service", "spawn failed", "no recipe"),
            ("service", "pool stopped growing", "too many mints crashed"),
            (
                "service",
                "stop did not settle",
                "the pool may retire another copy",
            ),
            ("companion", "exited", "status 1"),
            ("companion", "start failed", "no such file"),
            ("companion", "parked", "3 consecutive failures"),
            (
                "companion",
                "not started",
                "the control socket is unavailable",
            ),
            ("accept", "stopped", "Too many open files"),
            ("accept", "dropped", "cannot spawn a handler thread"),
        ];
        let normal = [
            ("service", "armed"),
            ("service", "queued"),
            ("service", "crashed"),
            ("service", "dropped"),
            ("service", "stopped"),
            ("service", "spawned"),
            ("service", "retiring"),
            ("companion", "out"),
            ("companion", "err"),
            ("companion", "started"),
            ("companion", "restarting"),
            ("accept", "deferred"),
            ("accept", "recovered"),
        ];
        let write = |record: &str, verb: &str, detail: &str| match record {
            "service" => log.service("develop/ジョブ.1", verb, Some(detail)),
            "companion" => log.companion("@acme/jobs", verb, Some(detail)),
            _ => log.accept("tcp", verb, Some(detail)),
        };
        for (record, verb) in normal {
            write(record, verb, "fine");
        }
        log.client(None, "refused", Some("bad password"));
        log.reload("Reload failed · daemon.afk:3:1: error · previous config still active");
        log.memory("runs uncapped");
        log.exit("graceful", 0);
        assert_eq!(lock(&told).clone(), Vec::<String>::new(), "no error yet");

        for (record, verb, detail) in errors {
            write(record, verb, detail);
        }
        log.socket_unavailable("Address already in use");
        log.panic("panicked at src/x.rs: boom");
        let told = lock(&told).clone();
        assert_eq!(told.len(), errors.len() + 2, "{told:#?}");
        assert_eq!(
            told[0],
            "service develop/ジョブ.1: error (board unreachable — 失败)"
        );
        assert_eq!(told[5], "companion @acme/jobs: exited (status 1)");
        assert_eq!(
            told[10],
            "accept tcp: dropped (cannot spawn a handler thread)"
        );
        assert_eq!(told[11], "socket unavailable: Address already in use");
        assert_eq!(told[12], "panic: panicked at src/x.rs: boom");
        // Each is told as the log writes it.
        let text = journal.text();
        for line in &told {
            assert!(text.contains(line.as_str()), "{line} not in {text}");
        }

        // A disabled log still tells its hook.
        let disabled = DaemonLog::disabled();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let seen = Arc::clone(&seen);
            disabled.on_error(move |text| lock(&seen).push(text.to_owned()));
        }
        disabled.service("develop/triage", "abandoned", Some("init failed"));
        assert_eq!(
            lock(&seen).clone(),
            ["service develop/triage: abandoned (init failed)"]
        );
    }

    /// A `daemon.log` writer that panics on its first write, then records what it is given.
    struct PanicsOnFirstWrite {
        panicked: bool,
        out: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for PanicsOnFirstWrite {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.panicked {
                self.panicked = true;
                panic!("the daemon.log writer panicked mid-record");
            }
            lock(&self.out).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_panic_inside_a_write_does_not_silence_the_later_lines() {
        // The panic poisons the writer's lock; the transcript still carries every record after
        // it, byte for byte.
        let out = Arc::new(Mutex::new(Vec::new()));
        let sink = FileSink(Mutex::new(Box::new(PanicsOnFirstWrite {
            panicked: false,
            out: Arc::clone(&out),
        })));
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sink.write_line(LogStream::Stdout, b"260626 17:42:09.123 started\n");
        }));
        assert!(first.is_err(), "the first write panicked");
        assert!(sink.0.is_poisoned(), "…while it held the writer");

        let later = [
            "260626 17:42:10.004 accept tcp: 修复 🚨 recovered\n",
            "260626 17:42:11.500 exited: reason=graceful code=0\n",
        ];
        for line in later {
            sink.write_line(LogStream::Stdout, line.as_bytes());
        }
        assert_eq!(
            String::from_utf8_lossy(&lock(&out)),
            later.concat(),
            "the later lines reach the writer"
        );
    }

    /// Set in the child process that
    /// [`a_panic_inside_a_daemon_log_write_reaches_the_journal_without_deadlocking`] re-runs
    /// itself as.
    const PANIC_HOOK_CHILD: &str = "AFKD_TEST_DAEMONLOG_PANIC_HOOK_CHILD";

    #[test]
    fn a_panic_inside_a_daemon_log_write_reaches_the_journal_without_deadlocking() {
        if std::env::var_os(PANIC_HOOK_CHILD).is_some() {
            panic_hook_child();
            return;
        }
        // Re-run this test alone in a child process: a thread stuck inside a panic hook holds
        // std's hook lock, and libtest takes the hook once its tests are done, so a deadlock
        // would hang the whole test binary. The child is killed at the deadline instead.
        let name = concat!(
            module_path!(),
            "::a_panic_inside_a_daemon_log_write_reaches_the_journal_without_deadlocking"
        )
        .split_once("::")
        .unwrap()
        .1;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(PANIC_HOOK_CHILD, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let output = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            status.is_some_and(|status| status.success()),
            "the child failed or hung ({status:?}):\n{text}"
        );
        assert!(text.contains("1 passed"), "the child ran the test:\n{text}");
    }

    /// The child's half: a panic hook in the shape `headless::run` installs writes through a
    /// [`DaemonLog`] whose file writer panics on its first write, with the writer's guard held.
    fn panic_hook_child() {
        type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;
        const WORKER: &str = "daemonlog-panic-hook";

        let out = Arc::new(Mutex::new(Vec::new()));
        let journal = RecordingSink::shared();
        let file = FileSink(Mutex::new(Box::new(PanicsOnFirstWrite {
            panicked: false,
            out: Arc::clone(&out),
        })));
        let log = Arc::new(DaemonLog::over(
            Some(Arc::new(file) as Arc<dyn LogSink>),
            Arc::clone(&journal) as Arc<dyn LogSink>,
            LogFormat::Console,
            fixed(),
        ));

        // Forward only the worker's panic to the log, so the assertions below still print.
        let previous: Arc<Hook> = Arc::new(std::panic::take_hook());
        let (hook_log, hook_previous) = (Arc::clone(&log), Arc::clone(&previous));
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() == Some(WORKER) {
                hook_log.panic(&info.to_string());
            } else {
                hook_previous(info);
            }
        }));

        let (tx, rx) = std::sync::mpsc::channel();
        let worker_log = Arc::clone(&log);
        let worker = std::thread::Builder::new()
            .name(WORKER.to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker_log.started("0.0.0", 4242, Path::new("/srv/部署 🚀/daemon.afk"));
                }));
                let _ = tx.send(result.is_err());
            })
            .unwrap();

        // Fail before touching the hook again: while the worker is stuck inside the hook,
        // `take_hook` would never return.
        let caught = rx.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(
            caught,
            Ok(true),
            "the panic hook deadlocked on the daemon.log writer"
        );
        drop(std::panic::take_hook());
        std::panic::set_hook(
            Arc::into_inner(previous).expect("the test hook held the only other clone"),
        );
        worker.join().unwrap();

        // The journal carries the interrupted record and the hook's own.
        let text = journal.text();
        assert!(
            text.contains("started: version=0.0.0 pid=4242 config=/srv/部署 🚀/daemon.afk"),
            "the interrupted record reaches the journal: {text}"
        );
        assert!(
            text.contains("panic: panicked at")
                && text.contains("the daemon.log writer panicked mid-record"),
            "the hook's record reaches the journal: {text}"
        );

        // A later line still reaches the file writer; the interrupted and hook records do not.
        log.accept("tcp", "recovered", Some("修复 🚨"));
        log.exit("graceful", 0);
        assert_eq!(
            String::from_utf8_lossy(&lock(&out)),
            "260626 17:42:09.123 accept tcp: recovered (修复 🚨)\n\
             260626 17:42:09.123 exited: reason=graceful code=0\n",
            "the later lines reach the writer"
        );
    }
}
