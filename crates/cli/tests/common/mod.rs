//! Shared helpers for the end-to-end **service-run** tests (`e2e_*.rs`).
//!
//! Unlike `cli.rs` (which asserts routing/usage/config-fault behaviour without
//! ever letting a service do work), these suites spawn the real `afkd -i`
//! binary against a seeded `afkd.conf` and prove the supervisor actually
//! **fires a trigger, executes steps, and produces observable side effects** —
//! the layer that was previously untested end-to-end.
//!
//! ## Driving the interactive dashboard from a non-TTY test
//!
//! Running now requires `-i` (the headless streaming mode was removed), so the
//! child is the interactive TUI. crossterm reads key events from **stdin when
//! stdin is a TTY** and paints frames to `io::stdout()`, so the harness gives the
//! child a **pseudo-terminal slave as its stdin only** ([`spawn_pty`]) and leaves
//! stdout/stderr as ordinary pipes. The child also makes that slave its
//! **controlling terminal** (a `setsid` + `TIOCSCTTY` `pre_exec` hook) and opens it
//! with a known non-zero size, so crossterm's `size()` / `/dev/tty` path resolves even
//! on a CI runner with no ambient controlling tty and no `$TERM` — exactly the terminal
//! a real `afkd -i` session owns. The alternate-screen paint just lands on the drained
//! stdout pipe, so it never back-pressures. Tests drive the run by writing keystrokes
//! to the master ([`PtyMaster::write_all`]): `q` quits gracefully (drain → exit 0), and
//! `q`,`q`,`y` forces a quit (exit 130).
//!
//! ## Beating interval non-determinism
//!
//! An `interval` trigger fires repeatedly until interrupted, so naive
//! append-and-count assertions are flaky. Every config here uses a **sentinel
//! guard** — `if run_cmd "test ! -f done.marker" { …work…; run_cmd "touch done.marker" }`
//! — so only the *first* fire does work and every later fire is a no-op. This is
//! race-free because fires are serial (no overlap, ADR-0016 §4): by the second
//! tick the marker exists, so the artifact is stable no matter how many fires
//! happen before we interrupt. The trailing marker doubles as the **observable
//! completion signal**: once it exists, the work it follows is fully written, so
//! interrupting is safe.
//!
//! ## No hangs on failure
//!
//! Every wait is bounded by [`wait_or_kill`]: if the supervisor fails to drain
//! (e.g. a `sleep` that does not ride the stop token), the watchdog SIGKILLs it
//! and the test fails loudly rather than hanging the whole test binary.
#![allow(dead_code)]

pub mod loopback;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// The marker every guarded config touches **last**; its appearance means the
/// fire's observable work has fully completed.
pub const DONE: &str = "done.marker";

/// The path to the freshly built `afkd` binary.
pub fn bin_path() -> PathBuf {
    assert_cmd::cargo::cargo_bin("afkd")
}

/// A directory that doubles as the controlled `$HOME`, seeded with the **default**
/// config at `<dir>/.afkd/afkd.conf` (ADR-0020 §2). The no-`[PATH]` spawn
/// helpers point `HOME` at this dir, so `afkd run`/`validate` resolve the default
/// to this seeded file while the run's CWD stays `dir` (where sentinels/artifacts
/// land), keeping these suites independent of the developer's real `$HOME`.
pub fn dir_with_config(config: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let conf = dir.path().join(".afkd").join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk .afkd");
    std::fs::write(&conf, config).expect("write default config");
    dir
}

/// Write `body` to `<dir>/.afkd/<rel>` — a file sitting **beside** the default
/// config seeded by [`dir_with_config`]. `include` targets resolve relative to
/// the main config file's directory (`<dir>/.afkd/`), so this is where an
/// included `.conf` must land to be spliced in.
pub fn write_sibling(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(".afkd").join(rel);
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk sibling dir");
    std::fs::write(&path, body).expect("write sibling file");
}

/// A working directory whose `name` config file holds `config` — for the
/// `run PATH` case (ADR-0018), where the config is deliberately NOT the default,
/// so only an explicit positional can locate it (the positional overrides the
/// `$HOME` default, so these tests need no controlled home).
pub fn dir_with_named_config(name: &str, config: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join(name), config).expect("write config");
    dir
}

/// Spawn `afkd -i` in `dir` on a PTY, returning the child and the terminal master
/// so a test can drive the TUI with keystrokes (graceful `q`, forced `q`,`q`,`y`).
/// Running requires `-i` now (the headless mode is gone), so the child is the
/// interactive dashboard; [`spawn_pty`] wires its stdin to the PTY slave and leaves
/// stdout/stderr as pipes.
pub fn spawn_run(dir: &Path) -> (Child, PtyMaster) {
    spawn_pty(dir, &["-i"])
}

/// The read/write **master** end of a pseudo-terminal whose slave is the spawned
/// child's stdin. Owns the master fd; writing to it delivers keystrokes to the TUI
/// exactly as a terminal would (crossterm reads key events from stdin when stdin is
/// a TTY — which the slave is).
pub struct PtyMaster {
    fd: OwnedFd,
}

impl PtyMaster {
    /// Write raw bytes (keystrokes) to the terminal master — e.g. `b"q"` to begin a
    /// graceful quit. Panics on a write error; a short-write loops until drained.
    pub fn write_all(&self, bytes: &[u8]) {
        let mut written = 0;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(
                    self.fd.as_raw_fd(),
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                )
            };
            assert!(
                n > 0,
                "write to pty master failed: {}",
                std::io::Error::last_os_error()
            );
            written += n as usize;
        }
    }
}

/// Open a fresh pseudo-terminal, returning the owned `(master, slave)` fds. `winsize`
/// sizes the terminal: both spawn paths now pass `Some(...)` — the frame-capturing
/// harness needs the columns to render every list cell in full, and the stdin-only
/// [`spawn_pty_with_env`] path needs a non-zero geometry because its child makes the
/// slave a controlling terminal that crossterm's `size()` reads back. `None` opens a
/// null window — retained as the seam's neutral default. Factored so both the
/// on-disk-sentinel harness and the frame-capturing one share **one** `openpty` call.
fn open_pty(winsize: Option<libc::winsize>) -> (OwnedFd, OwnedFd) {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let ws_ptr = winsize
        .as_ref()
        .map_or(std::ptr::null(), |w| w as *const libc::winsize);
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            ws_ptr,
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    // SAFETY: `openpty` just handed us two fresh, exclusively-owned fds.
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    (master, slave)
}

/// Spawn `afkd` with explicit `args` in `dir` on a **pseudo-terminal**: the PTY
/// slave is the child's **stdin only** (a TTY, which the child makes its controlling
/// terminal so crossterm's `size()` / `/dev/tty` path resolves with no ambient tty or
/// `$TERM` — see [`spawn_pty_with_env`]), while stdout/stderr stay ordinary pipes
/// drained by [`wait_or_kill`]. Keeping stdout off the slave is what prevents
/// the deadlock: the TUI's alternate-screen paint lands on a drained pipe, so it never
/// back-pressures against an unread master mid-`draw()`. Returns the child and the
/// master fd wrapper. `HOME` is pinned to `dir` so a no-`[PATH]` invocation resolves
/// the ADR-0020 §2 default to `<dir>/.afkd/afkd.conf` ([`dir_with_config`]).
pub fn spawn_pty(dir: &Path, args: &[&str]) -> (Child, PtyMaster) {
    spawn_pty_with_env(dir, args, &[])
}

/// Like [`spawn_pty`], but sets each `(name, value)` in `extra_env` on the child in
/// addition to the pinned `HOME`. The only new spawn axis the scheduled-trigger
/// tests need: they pass `AFKD_FAKE_NOW=<instant>` so the binary's civil "now" is
/// pinned at/just-before a boundary. [`spawn_pty`] delegates here with an empty
/// slice, so existing callers are byte-identical.
pub fn spawn_pty_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (Child, PtyMaster) {
    // A real, fixed window (the frame-capturing geometry): the child makes its slave a
    // controlling terminal below, so it must report a non-zero size for crossterm's
    // size() path to lay out the dashboard on a runner with no ambient tty or `$TERM`.
    let winsize = libc::winsize {
        ws_row: CAPTURE_ROWS,
        ws_col: CAPTURE_COLS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (master, slave) = open_pty(Some(winsize));
    // The raw slave fd, captured before `slave` is moved into `Stdio`; the child
    // (post-fork) still sees this fd number and makes it its controlling terminal.
    let slave_raw = slave.as_raw_fd();
    let mut cmd = Command::new(bin_path());
    cmd.current_dir(dir)
        .env("HOME", dir)
        .envs(extra_env.iter().copied())
        .args(args)
        // The child's stdin is the PTY slave (a TTY); stdout/stderr stay pipes.
        .stdin(Stdio::from(slave))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the closure runs post-`fork`, pre-`exec`, and calls only async-signal-safe
    // libc functions (`setsid`, `ioctl`) with no allocation. `setsid` starts a fresh
    // session with no controlling terminal (a `Command` child is never a group leader),
    // then `TIOCSCTTY` claims the unowned PTY slave as this session's controlling
    // terminal — so crossterm can open `/dev/tty` with no ambient tty or `$TERM`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn afkd");
    // The parent's `slave` copy is closed when the `Command` (holding it) drops at the
    // end of this function, leaving the child as the only writer of the slave.
    (child, PtyMaster { fd: master })
}

/// The terminal geometry the frame-capturing harness pins by default
/// ([`spawn_captured`]): wide enough that the list's `State`/`Service`/`Trigger` columns
/// render in full, so content assertions are never defeated by truncation. The
/// `vt100::Parser` is sized to the same grid. A test that needs a different terminal
/// width (e.g. the narrow-column layout) reaches for [`spawn_captured_sized`].
const CAPTURE_ROWS: u16 = 40;
const CAPTURE_COLS: u16 = 100;

/// A **frame-capturing** interactive-TUI session: unlike [`spawn_pty`] (which discards
/// the render and asserts on disk), this wires the child's **stdout onto the PTY slave**
/// too, so the alternate-screen paint flows back to the master, and a dedicated reader
/// thread feeds every drained byte through a `vt100::Parser` that reconstructs the
/// screen grid. Tests [`send`](Self::send) keystrokes to the master and
/// [`wait_until`](Self::wait_until) the *rendered* screen satisfies a predicate — a
/// redraw signal, never a fixed settle sleep.
pub struct CapturedTui {
    child: Child,
    /// The write end of the PTY master (keystrokes to the TUI).
    master: PtyMaster,
    /// The reconstructed screen, updated by the reader thread on every redraw.
    parser: Arc<Mutex<vt100::Parser>>,
    /// The drain thread; ends on its own when the child's slave fds close at exit
    /// (Linux returns `EIO` on the master then), so no explicit join is needed.
    _reader: JoinHandle<()>,
}

impl CapturedTui {
    /// Write raw keystroke bytes to the terminal master — e.g. `b"x"` to stop the
    /// selected service, `b"\x12"` for Ctrl-R (reload). Reuses [`PtyMaster::write_all`].
    pub fn send(&self, bytes: &[u8]) {
        self.master.write_all(bytes);
    }

    /// The current reconstructed visible screen as text (rows joined by `\n`, trailing
    /// blanks trimmed). Assertions are plain substring checks against this.
    pub fn screen(&self) -> String {
        self.parser
            .lock()
            .expect("parser mutex")
            .screen()
            .contents()
    }

    /// Bounded-deadline poll: return `true` as soon as the **rendered** screen satisfies
    /// `pred`, or `false` when `budget` elapses. The reader thread keeps the screen
    /// current independently, so the decision to proceed is driven by *what has
    /// rendered* — the 20 ms cadence is only how often we re-inspect, never a settle
    /// delay.
    pub fn wait_until(&self, budget: Duration, pred: impl Fn(&str) -> bool) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            if pred(&self.screen()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for the child to exit within `budget`, collecting its output (a thin reuse of
    /// [`wait_or_kill`]) — for the quit test's exit-code assertion after a `q`.
    pub fn wait_exit(self, budget: Duration) -> Output {
        wait_or_kill(self.child, budget)
    }
}

/// Spawn `afkd` with `args` in `dir` on a `100x40` PTY as a [`CapturedTui`]: stdin **and**
/// stdout are wired to the slave (so the render flows back to the master), stderr is a
/// pipe, and a reader thread starts draining the master into a `vt100::Parser`. Because
/// the child's stdout now lands on the PTY, the drainer is mandatory — an unread master
/// would back-pressure the TUI mid-`draw()`. `HOME` is pinned to `dir` exactly as
/// [`spawn_pty`] does, so a bare `afkd -i` resolves the seeded default config.
pub fn spawn_captured(dir: &Path, args: &[&str]) -> CapturedTui {
    spawn_captured_with_env(dir, args, &[])
}

/// Like [`spawn_captured`], but sets each `(name, value)` in `extra_env` on the child in
/// addition to the pinned `HOME` — the frame-capturing counterpart of
/// [`spawn_pty_with_env`]. The quit-drain test uses it to lead the child's `PATH` with a
/// stub `claude`, so a `run_agent` fire parks in flight while the drain frame is captured.
/// [`spawn_captured`] delegates here with an empty slice, so existing callers are unchanged.
pub fn spawn_captured_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> CapturedTui {
    spawn_captured_sized(dir, args, extra_env, CAPTURE_COLS, CAPTURE_ROWS)
}

/// Like [`spawn_captured_with_env`], but on a `cols`×`rows` PTY instead of the pinned
/// default grid. The `vt100::Parser` is sized to match, so `screen()` reconstructs the
/// same geometry the child laid its frame out against — which is what lets a test observe
/// a *width-dependent* layout (the list hides its `Runs`/`Errors` columns on a narrow
/// terminal) end-to-end rather than only through a `TestBackend`.
pub fn spawn_captured_sized(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    cols: u16,
    rows: u16,
) -> CapturedTui {
    let winsize = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (master, slave) = open_pty(Some(winsize));
    // The child's stdout is a *second* handle onto the same slave, so its
    // alternate-screen paint flows to the master (stdin is the slave itself).
    let slave_out = slave.try_clone().expect("dup pty slave for stdout");
    let child = Command::new(bin_path())
        .current_dir(dir)
        .env("HOME", dir)
        .envs(extra_env.iter().copied())
        .args(args)
        .stdin(Stdio::from(slave))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn afkd");
    // Both slave handles were moved into the child; the parent now holds neither, so the
    // child is the sole slave owner and the master reads `EIO` once it exits.

    // Two independent master handles: one drives the reader thread (reads), the struct
    // keeps the other for `send` (writes). The two directions of a pty are independent,
    // so concurrent use from the two threads is sound.
    let read_master = master.try_clone().expect("dup pty master for reader");
    let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
    let reader_parser = Arc::clone(&parser);
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::read(
                    read_master.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            // `n <= 0` is EOF or `EIO` (Linux, once the child's slave fds close at exit):
            // either way the child is gone, so drop the drainer and end the thread.
            if n <= 0 {
                break;
            }
            reader_parser
                .lock()
                .expect("parser mutex")
                .process(&buf[..n as usize]);
        }
    });
    CapturedTui {
        child,
        master: PtyMaster { fd: master },
        parser,
        _reader: reader,
    }
}

/// Run a one-shot subcommand-style spawn with piped stdio (no PTY) — the historic
/// helper kept for callers that do not drive the interactive TUI.
pub fn spawn_with_args(dir: &Path, args: &[&str]) -> Child {
    Command::new(bin_path())
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn afkd")
}

/// Run a one-shot subcommand (e.g. `validate`) in `dir` and collect its output.
/// `HOME` is pinned to `dir` so a no-`[PATH]` subcommand resolves the ADR-0020 §2
/// default to `<dir>/.afkd/afkd.conf`.
pub fn run_subcommand(dir: &Path, sub: &str) -> Output {
    Command::new(bin_path())
        .current_dir(dir)
        .env("HOME", dir)
        .arg(sub)
        .output()
        .expect("run afkd subcommand")
}

/// Send `signum` to `child` — a best-effort `kill(2)`. Used to drive the **headless**
/// supervisor's shutdown (`libc::SIGINT`/`libc::SIGTERM` → graceful drain, a second
/// → forced) and its config reload (`libc::SIGHUP`). The pid comes straight from the
/// just-spawned `Child`.
pub fn signal_child(child: &Child, signum: libc::c_int) {
    // SAFETY: `kill` with a live child pid and a valid signal number.
    unsafe {
        libc::kill(child.id() as libc::pid_t, signum);
    }
}

/// Spawn a **headless** `afkd args…` (no `-i`, no PTY) with `HOME` pinned to `dir`
/// and `AFKD_HOME` cleared — the server/daemon path. stdin is null; stdout/stderr
/// are piped so [`wait_or_kill`] can collect them. The caller drives shutdown with
/// [`signal_child`] and reaps via [`wait_or_kill`].
pub fn spawn_headless(dir: &Path, args: &[&str]) -> Child {
    Command::new(bin_path())
        .current_dir(dir)
        .env("HOME", dir)
        .env_remove("AFKD_HOME")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn afkd (headless)")
}

/// The headless run/observe/signal cycle: spawn a bare `afkd args…` (the console
/// supervisor), wait until `sentinel` appears — proving a fire completed its
/// observable work — then send `signum` (SIGINT/SIGTERM) to drain it and collect the
/// output. The console counterpart to [`run_observing_pty`]. Panics if the sentinel
/// never appears within ten seconds.
pub fn run_observing_headless(
    dir: &Path,
    args: &[&str],
    sentinel: &str,
    signum: libc::c_int,
) -> Output {
    let child = spawn_headless(dir, args);
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    // The first SIGINT/SIGTERM begins the graceful drain (ADR-0026); the supervisor
    // drains and `run_headless` returns Graceful → exit 0.
    signal_child(&child, signum);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Poll for `path` to exist, up to `budget`. Returns whether it appeared.
pub fn wait_for(path: &Path, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for `child` to exit within `budget`, collecting its output. If it does
/// not, SIGKILL it and panic — so a stuck supervisor fails the test loudly
/// instead of hanging the test binary forever.
pub fn wait_or_kill(child: Child, budget: Duration) -> Output {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(budget) {
        Ok(res) => res.expect("collect child output"),
        Err(_) => {
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
            panic!("afkd -i (pid {pid}) did not exit within {budget:?}");
        }
    }
}

/// The canonical run/observe/quit cycle: spawn `afkd -i`, wait until `sentinel`
/// (relative to `dir`) appears — proving a fire completed its observable work —
/// then write `q` to quit gracefully and return the collected output. Panics if
/// the sentinel never appears within ten seconds.
pub fn run_observing(dir: &Path, sentinel: &str) -> Output {
    run_observing_with_args(dir, &["run"], sentinel)
}

/// The run/observe/quit cycle for a **bare** `afkd -i` (ADR-0029): no `[PATH]`.
/// `HOME` is pinned to `dir` by [`spawn_pty`], so the empty args resolve the seeded
/// default config ([`dir_with_config`]).
pub fn run_observing_bare(dir: &Path, sentinel: &str) -> Output {
    run_observing_with_args(dir, &[], sentinel)
}

/// The bare `afkd -i` run/observe/quit cycle with the civil "now" **pinned** to
/// `fake_now` (an RFC-3339 instant) via `AFKD_FAKE_NOW` on the child. This is the
/// only new spawn path the scheduled (`daily`/`hourly`) tests need: it positions the
/// binary's calendar just before a boundary so a wall-clock trigger fires
/// deterministically without real time passing (the seam in
/// `crates/system/src/wallclock.rs`). Waits for `sentinel` (10s), sends `q`, and
/// asserts the exit-0 drain plus that the sentinel appeared — the same contract as
/// [`run_observing_pty`], with the pinned-clock env added.
pub fn run_observing_bare_at(dir: &Path, sentinel: &str, fake_now: &str) -> Output {
    let (child, master) = spawn_pty_with_env(dir, &["-i"], &[("AFKD_FAKE_NOW", fake_now)]);
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    // `q` begins the graceful drain (ADR-0026); the supervisor drains → exit 0.
    master.write_all(b"q");
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The run/observe/quit cycle with explicit `args` — e.g. `run PATH` (ADR-0018).
///
/// Running requires `-i` now (the headless mode is gone), so this maps the historic
/// `run`-alias args onto the interactive flag the PTY harness drives: a leading `run`
/// (or its absence) becomes `-i`, and any trailing `[PATH]` is preserved. It then runs
/// through [`run_observing_pty`]. Panics if the sentinel never appears.
pub fn run_observing_with_args(dir: &Path, args: &[&str], sentinel: &str) -> Output {
    let mut mapped: Vec<&str> = vec!["-i"];
    match args.split_first() {
        // Drop a leading `run` alias word — `-i` already carries the run intent.
        Some((&"run", rest)) => mapped.extend_from_slice(rest),
        _ => mapped.extend_from_slice(args),
    }
    run_observing_pty(dir, &mapped, sentinel)
}

/// The PTY-backed run/observe/graceful-quit cycle: [`spawn_pty`] `afkd args…`, wait
/// for `sentinel` to appear, write `q` to the master (the TUI's graceful drain → exit
/// 0), then collect the output. Assertions stay on-disk (`read_trimmed`) + exit code,
/// exactly as the SIGINT harness did. Panics if the sentinel never appears.
pub fn run_observing_pty(dir: &Path, args: &[&str], sentinel: &str) -> Output {
    let (child, master) = spawn_pty(dir, args);
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    // `q` begins the graceful drain (ADR-0026); the supervisor drains and
    // `run_interactive` returns Graceful → exit 0.
    master.write_all(b"q");
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The per-run transcripts a service left under `<root>/.afkd/runs/<service>/`
/// (ADR-0050 §3): the `run.log` inside each run's scratch dir. Empty when the service
/// never ran a body — or, before the tee reached the interactive path, always.
///
/// Matches that one filename at that one level of nesting, never a glob: an agent is
/// free to write its own `.log` files into its scratch dir, and they are not run logs.
///
/// Sorted by path only so panic output is stable: that order is **not** chronological
/// (a same-second collision appends a `-<millis>` suffix to the run dir's name), and a
/// service's `init`/`cleanup` bodies mint run dirs of their own. Assert **existentially**
/// over the returned logs, never by index or count.
pub fn run_logs(root: &Path, service: &str) -> Vec<PathBuf> {
    let runs = root.join(".afkd").join("runs").join(service);
    let Ok(entries) = std::fs::read_dir(&runs) else {
        return Vec::new();
    };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path().join("run.log"))
        .filter(|p| p.is_file())
        .collect();
    logs.sort();
    logs
}

/// Read a produced artifact (relative to `dir`), trimmed of trailing newline.
pub fn read_trimmed(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .trim_end()
        .to_string()
}

/// Whether `git` is on PATH (the worktree suite skips loudly if it is not).
pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether `bwrap` is on PATH (the sandbox-nesting suite skips loudly if it is
/// not — the `git_available` idiom, so a `bwrap`-less host stays green). Only a
/// cheap PATH probe; whether a confined run can actually *execute* here (userns may
/// be denied) is the stronger [`sandbox_confinement_usable`] gate.
pub fn bwrap_available() -> bool {
    Command::new("bwrap")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// A **preflight probe**: can a confined run actually execute on this host? Spawns
/// the real binary against a minimal `in_sandbox { … }` config (network none,
/// `read_only "/usr" "/etc"`) whose guarded body touches a marker, and returns
/// whether the marker appears within a short budget, then quits. Unlike
/// [`bwrap_available`] (a mere PATH probe), this is the honest gate for the
/// nesting test: it also skips when `bwrap` is *present* but unprivileged user
/// namespaces are denied (the nested-sandbox CI case `live_bwrap_confinement.rs`
/// guards). Non-panicking — it returns a bool and does not use `run_observing`'s
/// asserts, so a denied-userns host degrades to a loud skip, not a failure.
pub fn sandbox_confinement_usable() -> bool {
    let dir = dir_with_config(
        r#"
        sandbox locked { network none; read_only "/usr" "/etc" }
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              in_sandbox locked { run_cmd "touch done.marker" }
            }
          }
        }
        "#,
    );
    let (child, master) = spawn_pty(dir.path(), &["-i"]);
    let appeared = wait_for(&dir.path().join(DONE), Duration::from_secs(5));
    master.write_all(b"q");
    let _ = wait_or_kill(child, Duration::from_secs(10));
    appeared
}

/// Whether `python3` is on PATH (the bundled-skill suite skips loudly if it is
/// not — the `git_available` idiom, so a python-less CI image stays green).
pub fn python3_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The absolute path to the first `python3` on `PATH`. A bundled-skill test
/// invokes the interpreter **by absolute path** so the child's own `PATH` can be
/// set independently (e.g. a stub `git` present, or an empty dir so `git` is
/// absent) without disturbing how python itself is located. Panics if none
/// resolves — callers gate on [`python3_available`] first.
pub fn python3_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH (gate on python3_available first)")
}

/// The workspace-root `skills/<rel>` path — `CARGO_MANIFEST_DIR` (the `cli` crate)
/// joined with `../../skills`. Lets a bundled-skill test run the real skill script
/// (e.g. `skill_path("gitea/post_comment.py")`). Breaks loudly (file-not-found) if
/// the skills tree moves, rather than silently passing.
pub fn skill_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../skills")
        .join(rel)
}

/// Turn `dir` into a git repo with one commit, so `HEAD` exists for
/// `in_worktree HEAD`. Commits whatever already lives in `dir` (the seeded
/// `afkd.conf` plus a seed file).
pub fn git_init_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .current_dir(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "e2e@example.com"]);
    git(&["config", "user.name", "e2e"]);
    std::fs::write(dir.join("seed.txt"), "seed\n").expect("write seed");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "seed"]);
}
