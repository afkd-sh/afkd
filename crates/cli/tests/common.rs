//! Shared helpers for the end-to-end **service-run** tests (`e2e_*.rs`).
//!
//! Unlike `cli.rs` (which asserts routing/usage/config-fault behaviour without
//! ever letting a service do work), these suites spawn the real `afkd`
//! binary against a seeded `daemon.afk` and prove the supervisor actually
//! **runs a trigger, executes steps, and produces observable side effects** —
//! the layer no other suite tests end-to-end.
//!
//! ## Driving a headless run from a non-TTY test
//!
//! None of these tests assert anything about the rendered dashboard — they need a
//! supervised run that runs a trigger and a clean shutdown. That is exactly what the
//! **headless** path (a bare `afkd`, no `-i`) provides, and its shutdown is
//! signal-driven, so the whole PTY / controlling-terminal apparatus is unnecessary
//! here. The harness spawns bare `afkd` with `HOME` pinned to the run dir and stdin
//! wired to `/dev/null` ([`spawn_headless`]), waits for the run to touch an on-disk
//! **sentinel**, then delivers `SIGINT` to drive the supervisor's graceful drain
//! (→ exit 0); a **second `SIGINT` forces** the quit (→ exit 130). This is the same
//! supervisor teardown the TUI's `q` / `q`,`q`,`y` sequence raises — cleanup,
//! in-flight completion, and `kill_all` all live in the supervisor, not the
//! front-end — so an on-disk assertion is invariant to which front-end drove it.
//! (The dashboard-render suites that genuinely need a TUI use the separate
//! frame-capturing [`spawn_captured`] path.)
//!
//! ## Beating interval non-determinism
//!
//! An `interval` trigger runs repeatedly until interrupted, so naive
//! append-and-count assertions are flaky. Every config here uses a **sentinel
//! guard** —
//!
//! ```text
//! on_run proc(_run: afkd.Run) {
//!   match sh("test ! -f done.marker") {
//!     Ok(_) => {
//!       …work…
//!       $ touch done.marker
//!     }
//!     Err(_) => { }
//!   }
//! }
//! ```
//!
//! — so only the *first* run does work and every later run is a no-op. This is
//! race-free because runs are serial (no overlap, ADR-0016 §4): by the second
//! tick the marker exists, so the artifact is stable no matter how many runs
//! happen before we interrupt. The trailing marker doubles as the **observable
//! completion signal**: once it exists, the work it follows is fully written, so
//! interrupting is safe.
//!
//! ## No hangs on failure
//!
//! Every wait is bounded by [`wait_or_kill`]: if the supervisor fails to drain
//! (e.g. a `sleep` that does not ride the stop token), the watchdog SIGKILLs it
//! and the test fails loudly rather than hanging the whole test binary.
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tempfile::TempDir;

pub(crate) mod loopback;

pub(crate) mod releases;

pub(crate) mod cloudlink;

/// The marker every guarded config touches **last**; its appearance means the
/// run's observable work has fully completed.
pub(crate) const DONE: &str = "done.marker";

/// The path to the freshly built `afk` binary: every verb, script and `--install` goes through it.
pub(crate) fn afk_path() -> PathBuf {
    assert_cmd::cargo::cargo_bin("afk")
}

/// The path to the freshly built `afkd` binary: every bare-run daemon is spawned from it.
pub(crate) fn afkd_path() -> PathBuf {
    assert_cmd::cargo::cargo_bin("afkd")
}

/// afkd's three directories under a temp `$HOME` (ADR-0075), spelled **once** for
/// the whole e2e suite. Every fixture that plants a file where afkd will look for it
/// — or asserts one is absent — goes through these rather than re-deriving the
/// layout, so the split lives in one place on the test side too.
///
/// `home` is the directory the spawn helpers pin `$HOME` to (and clear every other
/// anchor around, see [`clear_layout_env`]), so these are exactly what the spawned
/// binary resolves.
pub(crate) fn config_dir(home: &Path) -> PathBuf {
    home.join(".config").join("afkd")
}

/// afkd's state directory under a temp `$HOME` — lock, socket, `status.json`,
/// `claims.json`, `due.json`, `tally.json`, `codex-sessions.json`, `codex-rollouts/`,
/// `daemon.log[.old]`, the run corpus under `runs/` and each installed plugin's own
/// directory under `plugin-state/`.
pub(crate) fn state_dir(home: &Path) -> PathBuf {
    home.join(".local").join("state").join("afkd")
}

/// The state directory of the plugin installed as `name` (`@test/kanban`) under a temp
/// `$HOME` — `<state dir>/plugin-state/<name>`, which every child of the plugin is handed.
pub(crate) fn plugin_state_dir(home: &Path, name: &str) -> PathBuf {
    state_dir(home).join("plugin-state").join(name)
}

/// The run corpus root under a temp `$HOME` — `<state dir>/runs`.
pub(crate) fn runs_root(home: &Path) -> PathBuf {
    state_dir(home).join("runs")
}

/// The ephemeral run root under a temp `$HOME` — `<home>/tmp/afkd/runs`, where a
/// `keep_runs On_Fail` service (the default) mints its live scratch under the `TMPDIR`
/// [`home_env`] pins.
pub(crate) fn temp_runs_root(home: &Path) -> PathBuf {
    home.join("tmp").join("afkd").join("runs")
}

/// The `HOME` and `TMPDIR` a spawned `afkd` runs under: `TMPDIR` is `<home>/tmp`, made
/// here, so a `keep_runs On_Fail` service's live scratch is minted in the test's own tree
/// and never in the host temp a parallel test's same-named service shares.
pub(crate) fn home_env(home: &Path) -> [(&'static str, PathBuf); 2] {
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).expect("mk the pinned TMPDIR");
    [("HOME", home.to_owned()), ("TMPDIR", tmp)]
}

/// The default entry file under a temp `$HOME` — `<config dir>/daemon.afk` (reference §12.2).
pub(crate) fn daemon_afk(home: &Path) -> PathBuf {
    config_dir(home).join("daemon.afk")
}

/// The control socket under a temp `$HOME` — `<state dir>/sock`, its leaf `sock`, not
/// `afkd.sock` (ADR-0060 §4, ADR-0075).
pub(crate) fn socket_path(home: &Path) -> PathBuf {
    state_dir(home).join("sock")
}

/// The daemon log under a temp `$HOME` — `<state dir>/daemon.log` (ADR-0065).
pub(crate) fn daemon_log(home: &Path) -> PathBuf {
    state_dir(home).join("daemon.log")
}

/// Removes **every** anchor afkd reads except the `$HOME` the caller pins (ADR-0075).
/// Without this a developer with `$AFKD_HOME` or any `$XDG_*_HOME` exported gets a
/// suite that resolves — and writes — outside its temp dir, which is precisely the
/// failure mode a lone `.env_remove("AFKD_HOME")` would prevent for only one of the
/// three. Every spawn helper in this module routes through it. `$CLAUDE_CONFIG_DIR`
/// goes too, so a claude call resolves its conversations under the pinned `$HOME`
/// and afkd never moves one in the developer's own.
pub(crate) fn clear_layout_env(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
}

/// Arms `PR_SET_PDEATHSIG(SIGKILL)` on `cmd` so the **kernel** SIGKILLs the spawned
/// daemon the moment its spawning *thread* exits — the backstop for the abnormal
/// deaths the [`Daemon`] `Drop` guard cannot reach (a `SIGKILL`ed or orphaned test
/// binary never unwinds, so its `Drop` never runs). Every real-`afkd` spawn path
/// routes through here.
///
/// Two subtleties a future reader should not "fix":
///
/// - **Fires on spawning-*thread* exit, not process exit.** On the orderly path that
///   thread is the test's own body, which ends *after* `Drop`/[`wait_or_kill`] has
///   already reaped — so pdeathsig only ever bites the abnormal deaths, which is
///   exactly its job. It does not replace the `Drop` guard; it backstops it.
/// - **Survives the child's `execve` of `target/*/afkd`.** `execve` clears the
///   pdeathsig disposition only for set-uid / set-gid / file-capability images; the
///   dev `afkd` is none of those, so the arming outlives the exec — it is not a
///   non-bug to be removed.
pub(crate) fn arm_pdeathsig(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs in the forked child before `execve`, so it must be
    // async-signal-safe — a single `prctl` is. It never touches the parent's memory.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

/// A spawned real `afkd` process that **kills and reaps itself on `Drop`** —
/// including on unwind. **The rule this type exists to enforce: a test that spawns a
/// real process owns its lifetime, and must tear it down in `Drop`.**
///
/// Rust's `std::process::Child` does *not* kill on drop (documented std behaviour, not
/// an oversight), so a bare `Child` held by a **panicking** — or early-returning, or
/// timed-out — test leaks a daemon that outlives the run. Where an afkd service runs
/// `cargo test` inside afkd's own systemd cgroup, a leaked daemon wedges the unit's
/// restart: systemd will not mark the unit inactive until its cgroup is empty, and
/// `Restart=always` only fires after deactivation. This guard closes that hole — hold
/// every real spawn in a `Daemon` and the child dies with the test. It is the same
/// pattern [`loopback::Loopback`] already uses for its HTTP stub; do not add a second.
///
/// ## Tearing down the whole tree, not just the daemon
///
/// The daemon puts every child it spawns in that child's **own** process group and
/// reaps them (`kill_all` — a `killpg` SIGKILL over each tracked group) only on the
/// **forced** shutdown: the *second* interrupt during the drain. A lone `killpg` of the
/// daemon's own group would therefore reach only the daemon and orphan its children one
/// layer down (an agent worker, a sandboxed `bwrap`, a `run_cmd`). So `Drop`
/// **escalates**: a first `SIGINT` for a graceful drain, then — if that does not land —
/// a second `SIGINT` to force `kill_all` (reaping the child groups), and finally a
/// `SIGKILL` floor so a wedged daemon can never linger. On the normal path the guard is
/// already emptied by [`wait_or_kill`] (or [`Daemon::into_child`]), so `Drop`
/// no-ops and none of this teardown cost is paid.
pub(crate) struct Daemon(Option<Child>);

/// How long `Drop` waits for the first `SIGINT`'s graceful drain before forcing, and
/// then for the forced `kill_all` before the `SIGKILL` floor. Only ever paid on the
/// leak path (panic / early return); the normal path consumes the guard first, so its
/// `Drop` no-ops.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

impl Daemon {
    /// Wraps a freshly spawned child so it is killed and reaped on drop.
    pub(crate) fn new(child: Child) -> Self {
        Self(Some(child))
    }

    /// Consumes the guard, handing back the raw `Child` — for the reap helpers that take
    /// ownership and wait on it themselves ([`wait_or_kill`]). The emptied guard's later
    /// `Drop` is a no-op.
    pub(crate) fn into_child(mut this: Self) -> Child {
        this.0.take().expect("Daemon child already taken")
    }
}

impl Deref for Daemon {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.0.as_ref().expect("Daemon child already taken")
    }
}

impl DerefMut for Daemon {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("Daemon child already taken")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return; // consumed on the normal path (wait_or_kill / into_child)
        };
        // Already exited (e.g. a graceful reap that never consumed the guard)? Reap the
        // zombie and we are done.
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = child.id() as libc::pid_t;
        // SAFETY: `kill` with a live child pid and a valid signal number.
        unsafe { libc::kill(pid, libc::SIGINT) }; // graceful drain
        if reap_within(&mut child, DRAIN_GRACE) {
            return;
        }
        // The daemon did not drain: a second SIGINT forces the quit, which runs
        // `kill_all` over its tracked child groups (agent worker, `bwrap`, `run_cmd`).
        // SAFETY: `pid` is still this process's unreaped child, a zombie at worst, so it
        // cannot have been recycled for another process, and `kill` takes no pointer.
        unsafe { libc::kill(pid, libc::SIGINT) };
        if reap_within(&mut child, DRAIN_GRACE) {
            return;
        }
        // Floor: SIGKILL the daemon itself so it can never linger, then reap it so no
        // zombie is left behind.
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Polls `child.try_wait()` to `budget`, reaping and returning `true` as soon as it
/// exits; `false` if the deadline passes first. No thread is spawned (this runs inside
/// `Drop`), and a reaped child leaves no zombie behind.
fn reap_within(child: &mut Child, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether a process by `pid` is still present — `kill(pid, 0)` succeeds. A guard that
/// has **reaped** its child leaves `ESRCH` here (fully gone, not a zombie), so the
/// leak-proof tests poll this to `false`. For a grandchild the test never reaps itself,
/// prefer [`proc_live`] (a lingering zombie still answers `kill 0`).
pub(crate) fn pid_present(pid: i32) -> bool {
    // SAFETY: signal 0 performs error checking without sending a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Whether `pid` names a **live** (non-zombie) process, read from `/proc/<pid>/stat`. A
/// missing entry or a `Z` state both count as gone: the daemon's orphaned grandchildren
/// are reaped by init (a subreaper), not the test, so after their group is `SIGKILL`ed
/// they may briefly linger as zombies that still answer `kill(pid, 0)`. Linux-only,
/// consistent with the rest of this Linux-only suite.
pub(crate) fn proc_live(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false; // no entry → gone
    };
    // `stat` is `pid (comm) state …`; `comm` may hold spaces or parens, so the state
    // field is the first token after the last `)`.
    let after = stat
        .rsplit_once(')')
        .map_or(stat.as_str(), |(_, rest)| rest);
    after.split_whitespace().next() != Some("Z")
}

/// A directory that doubles as the controlled `$HOME`, seeded with the **default**
/// entry at `<dir>/.config/afkd/daemon.afk` (reference §12.2, ADR-0075). The no-`[PATH]`
/// spawn helpers point `HOME` at this dir, so headless `afkd`/`validate` resolve the default
/// to this seeded file while the run's CWD stays `dir` (where sentinels/artifacts
/// land), keeping these suites independent of the developer's real `$HOME`.
pub(crate) fn dir_with_config(config: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let entry = daemon_afk(dir.path());
    std::fs::create_dir_all(entry.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(&entry, config).expect("write default config");
    dir
}

/// Writes `body` to `<config dir>/<rel>` — a file sitting **beside** the entry seeded by
/// [`dir_with_config`]: a package file such as `lun/lun.afk`, which an `import "lun"`
/// loads, or a plugin's settings file under `plugins/`.
pub(crate) fn write_sibling(dir: &Path, rel: &str, body: &str) {
    let path = config_dir(dir).join(rel);
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk sibling dir");
    std::fs::write(&path, body).expect("write sibling file");
}

/// A home whose `daemon.afk` imports each package in `packages` and then holds `main`
/// verbatim (which may open with its own plugin imports), with each package written to
/// `<pkg>/<pkg>.afk`, its directory naming it — the shape every dashboard group takes, since a
/// group is its package (reference §12.7).
pub(crate) fn dir_with_tree(main: &str, packages: &[(&str, &str)]) -> TempDir {
    let dir = dir_with_config("");
    write_tree(dir.path(), main, packages);
    dir
}

/// The std imports `src` uses and does not write itself, on one line, `;`-separated: each
/// std package, `afkd` or of the std, svc and ai collections, whose names it spells.
/// A fixture writer puts them on the file's first line, which every fixture leaves blank, so
/// line numbers stay put.
pub(crate) fn std_imports(src: &str) -> String {
    // Count an agent package used by a block's kind, `agent(claude)`, or by a member.
    let agent = |kind: &str| {
        let mut uses = vec![format!("agent({kind})")];
        uses.extend(
            ["agent(", "Agent", "Session", "Error", "session("].map(|u| format!("{kind}.{u}")),
        );
        uses
    };
    let packages: [(&str, Vec<String>); 19] = [
        ("afkd", vec!["afkd.".into()]),
        ("std:bool", vec!["bool.to_str".into()]),
        ("std:duration", vec!["duration.to_str".into()]),
        ("std:env", vec!["env.".into()]),
        ("std:float", vec!["float.to_str".into()]),
        ("std:fs", vec!["fs.".into()]),
        ("std:git", vec!["git.".into()]),
        ("std:int", vec!["int.to_str".into()]),
        ("std:str", vec!["str.from_enum".into()]),
        ("std:time", vec!["time.".into()]),
        ("svc:daily", vec!["service(daily)".into()]),
        ("svc:fswatch", vec!["service(fswatch)".into()]),
        ("svc:hourly", vec!["service(hourly)".into()]),
        ("svc:interval", vec!["service(interval)".into()]),
        ("svc:manual", vec!["service(manual)".into()]),
        ("svc:monthly", vec!["service(monthly)".into()]),
        (
            "svc:webhook",
            vec!["service(webhook)".into(), "webhook.Request".into()],
        ),
        ("ai:claude", agent("claude")),
        ("ai:codex", agent("codex")),
    ];
    let imports: Vec<String> = packages
        .iter()
        .filter(|(path, uses)| {
            !src.contains(&format!("import \"{path}\""))
                && uses.iter().any(|u| src.contains(u.as_str()))
        })
        .map(|(path, _)| format!("import \"{path}\""))
        .collect();
    imports.join("; ")
}

/// `body` as a package file: the std imports it uses on its first line, a blank line,
/// then `body`.
pub(crate) fn package_file(body: &str) -> String {
    format!("{}\n\n{body}", std_imports(body))
}

/// The one body behind [`dir_with_tree`], and the edit a reload test makes to the tree it
/// seeded. A package dropped from `packages` stays on disk but is no longer imported, so it
/// no longer loads (reference §12.4).
pub(crate) fn write_tree(dir: &Path, main: &str, packages: &[(&str, &str)]) {
    let imports: String = packages.iter().fold(String::new(), |mut out, (pkg, _)| {
        let _ = writeln!(out, "import \"{pkg}\"");
        out
    });
    let gap = if imports.is_empty() { "" } else { "\n" };
    let std = std_imports(main);
    std::fs::write(daemon_afk(dir), format!("{std}\n\n{imports}{gap}{main}"))
        .expect("write daemon.afk");
    for (pkg, body) in packages {
        write_sibling(dir, &format!("{pkg}/{pkg}.afk"), &package_file(body));
    }
}

/// A `daemon.afk` with one `manual` service and no import: a config that names no plugin,
/// for the tests whose subject is the plugins tree rather than a config's use of it, and the
/// placeholder entry a client or probe home needs only so it loads.
pub(crate) const NEUTRAL: &str =
    "import \"afkd\"; import \"svc:manual\"\n\nnoop :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ true\n  }\n}\n";

/// A **client** home: [`NEUTRAL`] as its `daemon.afk`, which names nothing a remote reply
/// could be confused with. A client reads no file of its own, so a gated daemon's password is
/// typed at its prompt, or piped on stdin with [`run_with_stdin`].
pub(crate) fn client_home() -> TempDir {
    dir_with_config(NEUTRAL)
}

/// The read/write **master** end of a pseudo-terminal whose slave is the spawned
/// child's stdin. Owns the master fd; writing to it delivers keystrokes to the TUI
/// exactly as a terminal would (crossterm reads key events from stdin when stdin is
/// a TTY — which the slave is).
pub(crate) struct PtyMaster {
    fd: OwnedFd,
}

impl PtyMaster {
    /// Writes raw bytes (keystrokes) to the terminal master — e.g. `b"q"` to begin a
    /// graceful quit. Panics on a write error; a short-write loops until drained.
    pub(crate) fn write_all(&self, bytes: &[u8]) {
        let mut written = 0;
        while written < bytes.len() {
            // SAFETY: `bytes[written..]` is a live slice of exactly `bytes.len() - written`
            // bytes, which `write` only reads, and `self.fd` holds the master open across the
            // call.
            let n = unsafe {
                libc::write(
                    self.fd.as_raw_fd(),
                    bytes[written..].as_ptr().cast::<libc::c_void>(),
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

/// Opens a fresh pseudo-terminal, returning the owned `(master, slave)` fds. `winsize`
/// sizes the terminal: the frame-capturing harness passes `Some(...)` because it needs
/// the columns to render every list cell in full, and its child reads that geometry
/// back through crossterm's `size()`. `None` opens a null window — retained as the
/// seam's neutral default. Callers are [`spawn_captured_sized`] (the TUI on the slave),
/// [`run_with_stderr_on_pty`] (only stderr on it), `e2e_script.rs`'s typed
/// `io.read_line` (only stdin on it) and `cli.rs`'s tty-stdout runs.
///
/// **Both ends are close-on-exec from the moment they exist.** `openpty` leaves them
/// inheritable, so a child another test spawns while this process holds the slave (a daemon,
/// or a stand-in sleeping out its 600 s) would inherit it, and the master would see neither
/// end-of-file nor `EIO` until that child exits. Setting the flag with `fcntl` afterwards
/// leaves a window for exactly that spawn, so the master is opened with `O_CLOEXEC` and the
/// slave is taken from it with `TIOCGPTPEER`, which takes open flags too. A child's own
/// stdio is a `dup2` of the slave, which does not carry the flag, so handing the slave to a
/// child through `Stdio` still works.
pub(crate) fn open_pty(winsize: Option<libc::winsize>) -> (OwnedFd, OwnedFd) {
    // SAFETY: `posix_openpt` takes only flags and makes a new fd or fails.
    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    assert!(
        master_fd >= 0,
        "posix_openpt failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `posix_openpt` just handed us a fresh, exclusively-owned fd.
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    // SAFETY: `master` is an open pty master, and `grantpt` takes no pointer.
    let rc = unsafe { libc::grantpt(master.as_raw_fd()) };
    assert_eq!(rc, 0, "grantpt failed: {}", std::io::Error::last_os_error());
    // SAFETY: `master` is an open pty master, and `unlockpt` takes no pointer.
    let rc = unsafe { libc::unlockpt(master.as_raw_fd()) };
    assert_eq!(
        rc,
        0,
        "unlockpt failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `TIOCGPTPEER` on a pty master takes open flags as its argument, no pointer, and
    // makes a new fd for the slave or fails.
    let slave_fd = unsafe {
        libc::ioctl(
            master.as_raw_fd(),
            libc::TIOCGPTPEER,
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    assert!(
        slave_fd >= 0,
        "TIOCGPTPEER failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `TIOCGPTPEER` just handed us a fresh, exclusively-owned fd.
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    if let Some(winsize) = winsize {
        // SAFETY: `winsize` is a live `libc::winsize`, which `TIOCSWINSZ` only reads, and
        // `master` holds the master open across the call.
        let rc = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const winsize) };
        assert_eq!(
            rc,
            0,
            "TIOCSWINSZ failed: {}",
            std::io::Error::last_os_error()
        );
    }
    (master, slave)
}

/// A pidfd for `child`, which must still be unreaped so its pid cannot have been reused:
/// readable once the child has exited. Linux-only, like the rest of this suite.
pub(crate) fn pidfd(child: &Child) -> OwnedFd {
    let pid = child.id() as libc::pid_t;
    // SAFETY: `pidfd_open` takes a pid and a flags word, no pointer, and makes a new fd or
    // fails.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    assert!(
        fd >= 0,
        "pidfd_open({pid}) failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `pidfd_open` just handed us a fresh, exclusively-owned fd.
    unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) }
}

/// How long [`drain_exited_pty`] waits for the next byte before it calls the master drained.
pub(crate) const PTY_DRAIN_IDLE: Duration = Duration::from_secs(1);

/// The most [`drain_exited_pty`] reads in all, from its start, however steadily bytes arrive.
pub(crate) const PTY_DRAIN_CAP: Duration = Duration::from_secs(5);

/// Polls `fds` until one is ready, or until `deadline` (`None` waits for ever), retrying on
/// `EINTR`; the number of ready fds, `0` on the deadline.
fn poll_until(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> usize {
    loop {
        let timeout_ms = deadline.map_or(-1, |at| {
            // Round up, so a sub-millisecond rest does not spin.
            let rest = at.saturating_duration_since(Instant::now());
            rest.as_millis().min(i32::MAX as u128 - 1) as libc::c_int + 1
        });
        // SAFETY: `fds` is a live, writable slice of exactly `fds.len()` `pollfd`s.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc >= 0 {
            return rc as usize;
        }
        let err = std::io::Error::last_os_error();
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EINTR),
            "poll on a pty failed: {err}"
        );
    }
}

/// One read of `master` into `buf`, retrying on `EINTR`; `0` at end-of-file or `EIO`, which
/// is how Linux spells the last slave holder having gone.
fn read_master(master: BorrowedFd<'_>, buf: &mut [u8]) -> usize {
    loop {
        // SAFETY: `buf` is a live, writable slice of `buf.len()` bytes, and `master` holds the
        // master open across the call.
        let n = unsafe {
            libc::read(
                master.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n >= 0 {
            return n as usize;
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EIO) => return 0,
            Some(libc::EINTR) => {}
            _ => panic!("read from pty master failed: {err}"),
        }
    }
}

/// Reads `master`, handing each chunk to `on_bytes`, until the child whose pidfd is `child`
/// has exited and the master is drained ([`drain_exited_pty`]), or until the master itself
/// ends (end-of-file or `EIO`, once every slave holder is gone).
///
/// The master's own end is not enough to wait for: it comes only once *every* holder of the
/// slave is gone, and a process the child's test did not mean to involve may hold it. The
/// child's exit is what the reader waits for, so such a holder delays the read by
/// [`PTY_DRAIN_IDLE`] + [`PTY_DRAIN_CAP`] at most.
pub(crate) fn read_pty_until_exit(
    master: BorrowedFd<'_>,
    child: BorrowedFd<'_>,
    mut on_bytes: impl FnMut(&[u8]),
) {
    let mut buf = [0u8; 4096];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: child.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        poll_until(&mut fds, None);
        // The pidfd first: a stray holder that keeps the master readable must not keep the
        // read from handing off to the bounded drain, which still reads what the child left.
        if fds[1].revents != 0 {
            return drain_exited_pty(master, on_bytes);
        }
        if fds[0].revents != 0 {
            let n = read_master(master, &mut buf);
            if n == 0 {
                return;
            }
            on_bytes(&buf[..n]);
        }
    }
}

/// Reads what is left on `master` of a child that has exited, handing each chunk to
/// `on_bytes`. It ends at end-of-file or `EIO` (every slave holder gone), when nothing
/// arrives for [`PTY_DRAIN_IDLE`], or [`PTY_DRAIN_CAP`] after it started, whichever is first:
/// a stray holder of the slave, which would keep the master from ending, delays the read by
/// no more than [`PTY_DRAIN_IDLE`] + [`PTY_DRAIN_CAP`] past the child's exit.
pub(crate) fn drain_exited_pty(master: BorrowedFd<'_>, mut on_bytes: impl FnMut(&[u8])) {
    let cap = Instant::now() + PTY_DRAIN_CAP;
    let mut buf = [0u8; 4096];
    loop {
        let now = Instant::now();
        if now >= cap {
            return;
        }
        let mut fds = [libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if poll_until(&mut fds, Some((now + PTY_DRAIN_IDLE).min(cap))) == 0 {
            return;
        }
        let n = read_master(master, &mut buf);
        if n == 0 {
            return;
        }
        on_bytes(&buf[..n]);
    }
}

/// The terminal geometry the frame-capturing harness pins by default
/// ([`spawn_captured`]): wide enough that the list's `Service`/`State`/`Trigger` columns
/// render in full, so content assertions are never defeated by truncation. The
/// `vt100::Parser` is sized to the same grid. A test that needs a different terminal
/// width (e.g. the footer at 40 columns) reaches for [`spawn_captured_sized`].
const CAPTURE_ROWS: u16 = 40;
const CAPTURE_COLS: u16 = 100;

/// A **frame-capturing** TUI session (the `afk top` client): unlike the headless
/// sentinel harness (which discards any render and asserts on disk), this wires the
/// child's dashboard **stdout onto the PTY slave**
/// too, so the alternate-screen paint flows back to the master, and a dedicated reader
/// thread feeds every drained byte through a `vt100::Parser` that reconstructs the
/// screen grid. Tests [`send`](Self::send) keystrokes to the master and
/// [`wait_until`](Self::wait_until) the *rendered* screen satisfies a predicate — a
/// redraw signal, never a fixed settle sleep.
pub(crate) struct CapturedTui {
    /// The `afk top` client, guarded so a panicking capture test does not leak it (and
    /// its blocked reader thread). Its `Drop` kills+reaps the client, after which the
    /// `_reader` thread's read is bounded ([`read_pty_until_exit`]) and the thread ends.
    child: Daemon,
    /// The write end of the PTY master (keystrokes to the TUI).
    master: PtyMaster,
    /// The reconstructed screen, updated by the reader thread on every redraw, and the
    /// terminal's answers to the background queries it saw.
    parser: Arc<Mutex<vt100::Parser<Answering>>>,
    /// The drain thread; ends on its own within [`PTY_DRAIN_IDLE`] + [`PTY_DRAIN_CAP`] of the
    /// child's exit (sooner when its slave fds close and the master reads `EIO`), so no
    /// explicit join is needed.
    _reader: JoinHandle<()>,
}

impl CapturedTui {
    /// Writes raw keystroke bytes to the terminal master — e.g. `b"x"` to stop the
    /// selected service, `b"\x12"` for Ctrl-R (reload). Reuses [`PtyMaster::write_all`].
    pub(crate) fn send(&self, bytes: &[u8]) {
        self.master.write_all(bytes);
    }

    /// The current reconstructed visible screen as text (rows joined by `\n`, trailing
    /// blanks trimmed). Assertions are plain substring checks against this.
    pub(crate) fn screen(&self) -> String {
        self.parser
            .lock()
            .expect("parser mutex")
            .screen()
            .contents()
    }

    /// Every visible cell of screen row `row`, left to right, as `(contents, fgcolor)` — the
    /// grid-level read [`screen`](Self::screen) cannot give (it drops every attribute). Lets a
    /// test assert a *styled run* end to end — e.g. that the header's whole drain segment
    /// carries one hue, and that it is the same hue the `Stopping` badge paints on a service
    /// row — instead of only its text.
    pub(crate) fn row_cells(&self, row: u16) -> Vec<(String, vt100::Color)> {
        let parser = self.parser.lock().expect("parser mutex");
        let screen = parser.screen();
        let (_, cols) = screen.size();
        (0..cols)
            .map(|c| {
                screen.cell(row, c).map_or_else(
                    || (String::new(), vt100::Color::Default),
                    |cell| (cell.contents().to_owned(), cell.fgcolor()),
                )
            })
            .collect()
    }

    /// Whether each visible cell of screen row `row` is drawn in reverse video, left to right:
    /// the 16-colour footer badge's key block, or the `NO_COLOR` selection bar.
    pub(crate) fn row_inverse(&self, row: u16) -> Vec<bool> {
        let parser = self.parser.lock().expect("parser mutex");
        let screen = parser.screen();
        let (_, cols) = screen.size();
        (0..cols)
            .map(|c| screen.cell(row, c).is_some_and(vt100::Cell::inverse))
            .collect()
    }

    /// Whether each visible cell of screen row `row` is drawn bold and whether it is drawn dim,
    /// left to right: the weight a cell keeps under `NO_COLOR`, where it carries every cue.
    pub(crate) fn row_weights(&self, row: u16) -> Vec<(bool, bool)> {
        let parser = self.parser.lock().expect("parser mutex");
        let screen = parser.screen();
        let (_, cols) = screen.size();
        (0..cols)
            .map(|c| {
                screen
                    .cell(row, c)
                    .map_or((false, false), |cell| (cell.bold(), cell.dim()))
            })
            .collect()
    }

    /// The text of the `header` column on the first row naming `service`, sliced off the
    /// **grid** at the column the header label itself starts at. Both `Last Activity` and
    /// `Next Run` render a bare `format_elapsed` token, so the column is the only thing that
    /// tells an age from a countdown — a `contains`/`ends_with` scrape of the trimmed
    /// [`screen`](Self::screen) text cannot, and a wide CJK name in the `Service` cell defeats
    /// char-index slicing. The label's own width *is* the column width for both users
    /// (`"Last Activity"` is 13 cells, `"Next Run"` is 8), so no width const has to cross the
    /// crate boundary. `None` when the header row or the service row is not on screen.
    pub(crate) fn column_cell(&self, header: &str, service: &str) -> Option<String> {
        let parser = self.parser.lock().expect("parser mutex");
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        // Per-cell contents, so the index *is* the screen column: vt100 leaves the continuation
        // column of a wide glyph empty, which a char-index slice of the joined text would lose.
        let cells = |r: u16| -> Vec<String> {
            (0..cols)
                .map(|c| {
                    screen
                        .cell(r, c)
                        .map_or_else(String::new, |x| x.contents().to_owned())
                })
                .collect()
        };
        let first_row = |needle: &str| -> Option<(u16, Vec<String>)> {
            (0..rows).find_map(|r| {
                let row = cells(r);
                row.concat().contains(needle).then_some((r, row))
            })
        };
        let (_, header_row) = first_row(header)?;
        // The header's start column: walk the prefix that precedes the label in the joined text.
        let start =
            (0..header_row.len()).find(|&i| header_row[i..].concat().starts_with(header))?;
        let (_, row) = first_row(service)?;
        let end = (start + header.chars().count()).min(row.len());
        Some(row[start..end].concat().trim().to_owned())
    }

    /// Every OSC 11 background query the child wrote, in order: `true` when it came while the
    /// alternate screen was on, `false` when on the primary screen.
    pub(crate) fn background_queries(&self) -> Vec<bool> {
        self.parser
            .lock()
            .expect("parser mutex")
            .callbacks()
            .queries
            .clone()
    }

    /// How many DA1 device attributes queries the child wrote.
    pub(crate) fn device_attribute_queries(&self) -> usize {
        self.parser
            .lock()
            .expect("parser mutex")
            .callbacks()
            .device_attribute_queries
    }

    /// Sends the terminal's held answers ([`spawn_captured_late`]) now, late, in one write.
    pub(crate) fn release_answers(&self) {
        let held = std::mem::take(
            &mut self
                .parser
                .lock()
                .expect("parser mutex")
                .callbacks_mut()
                .held,
        );
        self.master.write_all(&held);
    }

    /// The trimmed text of every row carrying the **selection bar**, top to bottom.
    /// Selection is style-only (no cursor glyph), so it is invisible to
    /// [`screen`](Self::screen); this reads the vt100 cell attributes instead.
    /// A row counts as selected on **any** cue the TUI uses — the steel-blue `SELECTION_BG`
    /// (`Color::Indexed(24)`) at the 16-colour depth, its 24-bit spellings, the night
    /// `#232a45` on a dark terminal and the day `#dee8fc` on a light one, or `REVERSED` under
    /// `NO_COLOR` — so the assertion is palette-independent, as a client that picks its depth
    /// from its terminal requires.
    /// `REVERSED` also draws the footer's key badges at 16 colours, so it counts only on a row
    /// that is mostly reversed: the full-width bar always is, and a row of five badges, at
    /// most a third reversed, never is.
    pub(crate) fn selection_bar_rows(&self) -> Vec<String> {
        let parser = self.parser.lock().expect("parser mutex");
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        let mut out = Vec::new();
        for r in 0..rows {
            let cells: Vec<&vt100::Cell> = (0..cols).filter_map(|c| screen.cell(r, c)).collect();
            let tinted = cells.iter().any(|cell| {
                cell.bgcolor() == vt100::Color::Idx(24)
                    || cell.bgcolor() == vt100::Color::Rgb(0x23, 0x2a, 0x45)
                    || cell.bgcolor() == vt100::Color::Rgb(0xde, 0xe8, 0xfc)
            });
            let reversed = cells.iter().filter(|cell| cell.inverse()).count() * 2 > cells.len();
            let selected = tinted || reversed;
            if selected {
                let text: String = (0..cols)
                    .filter_map(|c| screen.cell(r, c).map(vt100::Cell::contents))
                    .collect();
                out.push(text.trim_end().to_owned());
            }
        }
        out
    }

    /// Bounded-deadline poll: return `true` as soon as the **rendered** screen satisfies
    /// `pred`, or `false` when `budget` elapses. The reader thread keeps the screen
    /// current independently, so the decision to proceed is driven by *what has
    /// rendered* — the 20 ms cadence is only how often we re-inspect, never a settle
    /// delay.
    pub(crate) fn wait_until(&self, budget: Duration, pred: impl Fn(&str) -> bool) -> bool {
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

    /// The [`wait_until`](Self::wait_until) shape for the style-carried selection: poll
    /// [`selection_bar_rows`](Self::selection_bar_rows) until `pred` accepts it, returning
    /// the accepted rows as `Ok` and the last-seen rows as `Err` so a failing caller can
    /// report what the grid actually held.
    pub(crate) fn wait_for_selection(
        &self,
        budget: Duration,
        pred: impl Fn(&[String]) -> bool,
    ) -> Result<Vec<String>, Vec<String>> {
        let deadline = Instant::now() + budget;
        loop {
            let rows = self.selection_bar_rows();
            if pred(&rows) {
                return Ok(rows);
            }
            if Instant::now() >= deadline {
                return Err(rows);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the child to exit within `budget`, collecting its output (a thin reuse of
    /// [`wait_or_kill`]) — for the quit test's exit-code assertion after a `q`.
    pub(crate) fn wait_exit(self, budget: Duration) -> Output {
        wait_or_kill(self.child, budget)
    }
}

/// Spawns `afkd` with `args` in `dir` on a `100x40` PTY as a [`CapturedTui`]: stdin **and**
/// stdout are wired to the slave (so the render flows back to the master), stderr is a
/// pipe, and a reader thread starts draining the master into a `vt100::Parser`. Because
/// the child's stdout now lands on the PTY, the drainer is mandatory — an unread master
/// would back-pressure the TUI mid-`draw()`. `HOME` is pinned to `dir` exactly as
/// [`spawn_headless`] does, so `afk top` resolves the seeded default socket/config.
pub(crate) fn spawn_captured(dir: &Path, args: &[&str]) -> CapturedTui {
    spawn_captured_with_env(dir, args, &[])
}

/// Like [`spawn_captured`], but sets each `(name, value)` in `extra_env` on the child in
/// addition to the pinned `HOME` — the frame-capturing counterpart of
/// [`spawn_headless_with_env`]. [`spawn_captured`] delegates here with an empty slice.
pub(crate) fn spawn_captured_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> CapturedTui {
    spawn_captured_sized(dir, args, extra_env, CAPTURE_COLS, CAPTURE_ROWS)
}

/// Like [`spawn_captured_with_env`], but on a `cols`×`rows` PTY instead of the pinned
/// default grid. The `vt100::Parser` is sized to match, so `screen()` reconstructs the
/// same geometry the child laid its frame out against — which is what lets a test observe
/// a *width-dependent* layout (the footer drops keys from the right at 40 columns)
/// end-to-end rather than only through a `TestBackend`. The terminal answers a
/// background query with [`DARK_BACKGROUND`], so a 24-bit client wears the night look.
pub(crate) fn spawn_captured_sized(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    cols: u16,
    rows: u16,
) -> CapturedTui {
    spawn_captured_answering(dir, args, extra_env, cols, rows, Some(DARK_BACKGROUND))
}

/// The OSC 11 reply of a terminal on the `#0d1117` ground the night look is tuned on, ended by
/// ST: what every captured terminal answers unless a test picks another.
pub(crate) const DARK_BACKGROUND: &[u8] = b"\x1b]11;rgb:0d0d/1111/1717\x1b\\";

/// The DA1 reply every captured terminal answers a device attributes query with: xterm's, a
/// VT220 with colour.
pub(crate) const DEVICE_ATTRIBUTES: &[u8] = b"\x1b[?62;22c";

/// The terminal side of the start-up queries: the [`vt100::Callbacks`] the captured screen's
/// parser runs, which records each OSC 11 background query and each DA1 query, and queues their
/// answers in order.
pub(crate) struct Answering {
    /// What the terminal answers a background query with, or `None` for a terminal without OSC
    /// 11, which answers only DA1.
    reply: Option<&'static [u8]>,
    /// Each background query seen, `true` when the alternate screen was on.
    queries: Vec<bool>,
    /// How many DA1 queries the terminal has seen.
    device_attribute_queries: usize,
    /// The answers to the queries seen, in order, not yet sent or held.
    owed: Vec<u8>,
    /// How many more bytes of the answer stream go out as soon as they are owed; the rest is
    /// held. `usize::MAX` for a terminal that answers at once.
    on_time: usize,
    /// The answers held back until the test calls [`CapturedTui::release_answers`].
    held: Vec<u8>,
}

impl Answering {
    /// Takes the answers owed so far that go out now: what is left of the `on_time` budget, and
    /// nothing once anything is held, so the answers keep their order. The rest is held.
    fn take_due(&mut self) -> Vec<u8> {
        let mut due = std::mem::take(&mut self.owed);
        let now = if self.held.is_empty() {
            due.len().min(self.on_time)
        } else {
            0
        };
        self.on_time -= now;
        self.held.extend(due.drain(now..));
        due
    }
}

impl vt100::Callbacks for Answering {
    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]]) {
        if matches!(params, [b"11", b"?"]) {
            self.queries.push(screen.alternate_screen());
            if let Some(reply) = self.reply {
                self.owed.extend_from_slice(reply);
            }
        }
    }

    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if (i1, i2, c) == (None, None, 'c') && matches!(params, [] | [[0]]) {
            self.device_attribute_queries += 1;
            self.owed.extend_from_slice(DEVICE_ATTRIBUTES);
        }
    }
}

/// Like [`spawn_captured_sized`], but the terminal answers a background query with `reply`
/// (an OSC 11 reply, any bytes at all, or `None` for a terminal without OSC 11) rather than the
/// dark ground. Every DA1 query is answered with [`DEVICE_ATTRIBUTES`], after the answer to any
/// query before it.
pub(crate) fn spawn_captured_answering(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    cols: u16,
    rows: u16,
    reply: Option<&'static [u8]>,
) -> CapturedTui {
    spawn_captured_late(dir, args, extra_env, reply, usize::MAX, (cols, rows))
}

/// Like [`spawn_captured_answering`], but only the first `on_time` bytes of the terminal's
/// answers go out when they are owed; the rest is held until
/// [`release_answers`](CapturedTui::release_answers), so the child sees them as late as the
/// test likes, whatever the host's load. `(cols, rows)` is the grid.
pub(crate) fn spawn_captured_late(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    reply: Option<&'static [u8]>,
    on_time: usize,
    (cols, rows): (u16, u16),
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
    let mut cmd = Command::new(afk_path());
    clear_layout_env(&mut cmd)
        .current_dir(dir)
        .envs(home_env(dir))
        // The palette follows `COLORTERM`, so a test's colours never depend on how the suite
        // was launched; a test that wants 24-bit sets it in `extra_env`.
        .env_remove("COLORTERM")
        .envs(extra_env.iter().copied())
        .args(args)
        .stdin(Stdio::from(slave))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::piped());
    arm_pdeathsig(&mut cmd);
    let child = cmd.spawn().expect("spawn afkd");
    // Open it while the child is unreaped, so its pid cannot have been reused; the reader
    // thread owns it, as the child itself is reaped by the guard in `CapturedTui`.
    let exited = pidfd(&child);
    // Both slave handles were moved into the child; the parent now holds neither, so the
    // child is the sole slave owner this process makes and the master reads `EIO` once it exits.

    // Two independent master handles: one drives the reader thread (reads), the struct
    // keeps the other for `send` (writes). The two directions of a pty are independent,
    // so concurrent use from the two threads is sound.
    let read_master = master.try_clone().expect("dup pty master for reader");
    // A third, for the reader thread's answers: the terminal replies on the input side.
    let answer_master = PtyMaster {
        fd: master.try_clone().expect("dup pty master for answers"),
    };
    let answering = Answering {
        reply,
        queries: Vec::new(),
        device_attribute_queries: 0,
        owed: Vec::new(),
        on_time,
        held: Vec::new(),
    };
    let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
        rows, cols, 0, answering,
    )));
    let reader_parser = Arc::clone(&parser);
    let reader = std::thread::spawn(move || {
        // The read ends on `EIO` (the child's slave fds closed at exit) or once the child has
        // exited and the master is drained, so the thread is gone shortly after the child.
        read_pty_until_exit(read_master.as_fd(), exited.as_fd(), |bytes| {
            let due = {
                let mut parser = reader_parser.lock().expect("parser mutex");
                parser.process(bytes);
                parser.callbacks_mut().take_due()
            };
            // Answered at once, outside the lock: the child waits only so long for it.
            if !due.is_empty() {
                answer_master.write_all(&due);
            }
        });
    });
    CapturedTui {
        child: Daemon::new(child),
        master: PtyMaster { fd: master },
        parser,
        _reader: reader,
    }
}

/// One [`run_with_stderr_on_pty`] run, collected after the child exited.
pub(crate) struct PtyRun {
    /// Everything the child wrote to its (piped) stdout.
    pub(crate) stdout: String,
    /// The raw bytes read off the PTY master: stderr, after the terminal's `\n` → `\r\n`.
    pub(crate) raw: Vec<u8>,
    /// The final screen those bytes paint on a [`CAPTURE_COLS`]×[`CAPTURE_ROWS`] terminal
    /// — rows joined by `\n`, trailing blanks trimmed.
    pub(crate) screen: String,
    /// The exit code, `None` when a signal ended it.
    pub(crate) code: Option<i32>,
}

/// Runs a one-shot subcommand to exit with **stderr on a terminal** and stdout piped — the
/// shape of an operator running `afk install … > log`, and the one that lets a test see
/// what a verb draws *only* when stderr is a terminal while still reading stdout apart.
///
/// stdin is null, `HOME` is pinned to `dir` as [`run_subcommand_args`] pins it, no `TERM` or
/// `NO_COLOR` reaches the child, and the PTY is sized like [`spawn_captured`]'s. The master is
/// drained on its own thread for the whole run — a child writing into a full PTY buffer would
/// otherwise block — until the slave's last holder exits (`EIO`) or the child has exited and
/// the master is drained ([`read_pty_until_exit`]), so a process that inherited the slave
/// delays the read by [`PTY_DRAIN_IDLE`] + [`PTY_DRAIN_CAP`] at most. The child is bounded at
/// 60 s: a miss kills it and fails the test rather than hanging the binary.
///
/// The terminal translates `\n` to `\r\n`, so assert on [`PtyRun::screen`]; reach for
/// [`PtyRun::raw`] only to see that a redraw happened at all.
pub(crate) fn run_with_stderr_on_pty(dir: &Path, args: &[&str]) -> PtyRun {
    run_with_stderr_on_pty_with_env(dir, args, &[])
}

/// Like [`run_with_stderr_on_pty`], but `NO_COLOR` and `TERM` are removed, then each
/// `(name, value)` in `env` is set, so a case names the terminal it means.
pub(crate) fn run_with_stderr_on_pty_with_env(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> PtyRun {
    let winsize = libc::winsize {
        ws_row: CAPTURE_ROWS,
        ws_col: CAPTURE_COLS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (master, slave) = open_pty(Some(winsize));
    let mut cmd = Command::new(afk_path());
    clear_layout_env(&mut cmd)
        .current_dir(dir)
        .envs(home_env(dir))
        .env_remove("NO_COLOR")
        .env_remove("TERM")
        .envs(env.iter().copied())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave));
    arm_pdeathsig(&mut cmd);
    let mut child = cmd.spawn().expect("spawn afk");
    // Open it while the child is unreaped, so its pid cannot have been reused.
    let exited = pidfd(&child);
    // The `Command` still owns the parent's slave handle; dropping it leaves the child the
    // sole holder this process makes, so the master reads `EIO` once the child exits.
    drop(cmd);

    let mut stdout = child.stdout.take().expect("piped stdout");
    let stdout_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let pty_reader = std::thread::spawn(move || {
        let mut raw = Vec::new();
        // The read ends on `EIO`, or once the child has exited and the master is drained,
        // whoever else still holds the slave.
        read_pty_until_exit(master.as_fd(), exited.as_fd(), |bytes| {
            raw.extend_from_slice(bytes);
        });
        raw
    });

    if !reap_within(&mut child, Duration::from_secs(60)) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("afk {args:?} did not exit within 60s with stderr on a pty");
    }
    let code = child.wait().expect("reaped status").code();
    let raw = pty_reader.join().expect("pty reader");
    let stdout = stdout_reader.join().expect("stdout reader");
    let mut parser = vt100::Parser::new(CAPTURE_ROWS, CAPTURE_COLS, 0);
    parser.process(&raw);
    let screen = parser.screen().contents();
    PtyRun {
        stdout,
        raw,
        screen,
        code,
    }
}

/// Runs a one-shot subcommand (e.g. `validate`) in `dir` and collect its output.
/// `HOME` is pinned to `dir` so a no-`[PATH]` subcommand resolves the ADR-0020 §2
/// default to `<dir>/.config/afkd/daemon.afk`.
pub(crate) fn run_subcommand(dir: &Path, sub: &str) -> Output {
    run_subcommand_with_env(dir, sub, &[])
}

/// The docs' check environment for the binary: each of the
/// [`afkd_lang::fence::DOC_SECRETS`] set to [`afkd_lang::fence::DOC_SECRET`], as a machine
/// that runs the docs' examples sets them and as the in-process check reads them. An
/// `extra_env` for [`run_subcommand_with_env`] or [`run_subcommand_args_with_env`].
pub(crate) fn doc_secret_env() -> Vec<(&'static str, &'static str)> {
    afkd_lang::fence::DOC_SECRETS
        .iter()
        .map(|name| (*name, afkd_lang::fence::DOC_SECRET))
        .collect()
}

/// Like [`run_subcommand`], but sets each `(name, value)` in `extra_env` on the child
/// in addition to the pinned `HOME` — the one-shot counterpart of
/// [`spawn_headless_with_env`]. `doctor` needs it: an executable readiness probe
/// resolves its program through the child's `PATH`, so proving a finding appears when
/// a worker CLI is absent and clears when a stub is present means running the *same*
/// config twice under two different `PATH`s.
pub(crate) fn run_subcommand_with_env(dir: &Path, sub: &str, extra_env: &[(&str, &str)]) -> Output {
    run_subcommand_args_with_env(dir, &[sub], extra_env)
}

/// Like [`run_subcommand`], but with a whole `args` slice rather than one subcommand
/// word — for a subcommand that carries a positional (`trace <service>/<run>`). Both
/// spellings delegate to [`run_subcommand_args_with_env`], so the pinned `$HOME` and the
/// cleared anchors are spelled exactly once.
pub(crate) fn run_subcommand_args(dir: &Path, args: &[&str]) -> Output {
    run_subcommand_args_with_env(dir, args, &[])
}

/// The one spawn every one-shot subcommand helper above routes through: `$HOME` pinned to
/// `dir`, every other anchor cleared, `extra_env` applied on top. `pub(crate)` for the
/// callers that need **both** axes at once — a control verb with its service positional and
/// a test-only wait override (`e2e_control.rs`).
pub(crate) fn run_subcommand_args_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Output {
    run_binary_args(&afk_path(), dir, args, extra_env)
}

/// [`run_subcommand_args`] for the daemon binary, `afkd`: its own help, version and refusals.
pub(crate) fn run_daemon_args(dir: &Path, args: &[&str]) -> Output {
    run_binary_args(&afkd_path(), dir, args, &[])
}

/// `binary args…` to completion, `$HOME` pinned to `dir`, every other anchor cleared.
fn run_binary_args(binary: &Path, dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(binary);
    clear_layout_env(&mut cmd)
        .current_dir(dir)
        .envs(home_env(dir))
        .envs(extra_env.iter().copied())
        .args(args)
        .output()
        .expect("run the binary")
}

/// Like [`run_subcommand_args`], but with `stdin` piped to the child and closed after it, so a
/// client verb's password prompt reads its answer off the pipe. Reaped under a bounded wait,
/// so a redial that parks fails loudly instead of hanging the suite.
pub(crate) fn run_with_stdin(dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    run_with_stdin_with_env(dir, args, &[], stdin)
}

/// [`run_with_stdin`], with each `(name, value)` in `extra_env` set on the child on top of the
/// pinned `HOME`, as [`run_subcommand_args_with_env`] sets it.
pub(crate) fn run_with_stdin_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    stdin: &[u8],
) -> Output {
    run_feeding(dir, args, extra_env, stdin, Stdio::piped())
}

/// [`run_with_stdin`], with `stdout` as the child's stdout in place of a pipe the test reads,
/// so its [`Output::stdout`] is empty.
pub(crate) fn run_with_stdout(dir: &Path, args: &[&str], stdin: &[u8], stdout: Stdio) -> Output {
    run_feeding(dir, args, &[], stdin, stdout)
}

/// A pipe's write end whose read end is already closed: the stdout `afk runs | head` leaves a
/// command once `head` has read its lines and gone. Every write to it fails with `EPIPE`.
pub(crate) fn closed_stdout() -> Stdio {
    let (reader, writer) = std::io::pipe().expect("make a pipe");
    drop(reader);
    Stdio::from(writer)
}

/// `/dev/full` opened for writing: every write to it fails with `ENOSPC`, as a full disk's
/// would.
pub(crate) fn full_stdout() -> Stdio {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .expect("open /dev/full");
    Stdio::from(full)
}

/// The spawn [`run_with_stdin_with_env`] and [`run_with_stdout`] share: `stdin` written to the
/// child and closed after it, its stdout `stdout`, and a bounded wait.
fn run_feeding(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    stdin: &[u8],
    stdout: Stdio,
) -> Output {
    let mut cmd = Command::new(afk_path());
    clear_layout_env(&mut cmd)
        .current_dir(dir)
        .envs(home_env(dir))
        .envs(extra_env.iter().copied())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn afkd");
    {
        let mut pipe = child.stdin.take().expect("the child's stdin is piped");
        pipe.write_all(stdin).expect("write the child's stdin");
    }
    wait_or_kill(Daemon::new(child), Duration::from_secs(30))
}

/// Sends `signum` to `child` — a best-effort `kill(2)` that drives the **headless**
/// supervisor's shutdown (`libc::SIGINT`/`libc::SIGTERM` → graceful drain, a second
/// → forced) and its config reload (`libc::SIGHUP`). The pid comes straight from the
/// just-spawned `Child`.
pub(crate) fn signal_child(child: &Child, signum: libc::c_int) {
    // SAFETY: `kill` with a live child pid and a valid signal number.
    unsafe {
        libc::kill(child.id() as libc::pid_t, signum);
    }
}

/// Spawns a **headless** `afkd args…` (no `-i`, no PTY) with `HOME` pinned to `dir`
/// and every other anchor cleared — the server/daemon path. stdin is null; stdout/stderr
/// are piped so [`wait_or_kill`] can collect them. The caller drives shutdown with
/// [`signal_child`] and reaps via [`wait_or_kill`].
pub(crate) fn spawn_headless(dir: &Path, args: &[&str]) -> Daemon {
    spawn_headless_with_env(dir, args, &[])
}

/// Like [`spawn_headless`], but sets each `(name, value)` in `extra_env` on the child
/// in addition to the pinned `HOME` — the headless counterpart of [`spawn_captured_with_env`].
/// It carries the env axes the tests need: `AFKD_FAKE_NOW=<instant>` (pin the binary's
/// civil "now" at/just-before a boundary for a wall-clock trigger), a stub-led `PATH`
/// (resolve a fake `claude`), and `AFKD_DAEMON_VERSION=<ver>` (override the daemon's
/// reported handshake version so an e2e can force daemon≠client and exercise the version
/// skew display). [`spawn_headless`] delegates here with an empty slice.
pub(crate) fn spawn_headless_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Daemon {
    spawn_headless_from(&afkd_path(), dir, args, extra_env)
}

/// Like [`spawn_headless_with_env`], but runs the afkd binary at `bin`, such as a copy a test
/// replaces while the daemon runs. [`spawn_headless_with_env`] delegates here with
/// [`afkd_path`].
pub(crate) fn spawn_headless_from(
    bin: &Path,
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Daemon {
    let mut cmd = headless_command(bin, dir, args, extra_env);
    Daemon::new(cmd.spawn().expect("spawn afkd (headless)"))
}

/// Like [`spawn_headless`], but with `stdout` as the daemon's stdout in place of a pipe the
/// test reads, so its [`Output::stdout`] is empty.
pub(crate) fn spawn_headless_with_stdout(dir: &Path, args: &[&str], stdout: Stdio) -> Daemon {
    let mut cmd = headless_command(&afkd_path(), dir, args, &[]);
    cmd.stdout(stdout);
    Daemon::new(cmd.spawn().expect("spawn afkd (headless)"))
}

/// The command [`spawn_headless_from`] and [`spawn_headless_with_stdout`] share: `bin args…`
/// from `dir` with `HOME` pinned to it, every other anchor cleared and `extra_env` set, stdin
/// null, stdout and stderr piped, and killed when the test process dies.
fn headless_command(bin: &Path, dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(bin);
    clear_layout_env(&mut cmd)
        .current_dir(dir)
        .envs(home_env(dir))
        .envs(extra_env.iter().copied())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    arm_pdeathsig(&mut cmd);
    cmd
}

/// Like [`spawn_headless`], but the daemon gets at most `address_space` bytes of address
/// space (`RLIMIT_AS`, soft and hard) and leaves no core file if it aborts past it — what
/// an e2e needs to tell a load that fits from one that takes the daemon down. glibc
/// reserves 64 MiB of address space for each thread's malloc arena, which would count
/// against the cap, so the daemon runs with one arena (`MALLOC_ARENA_MAX=1`).
pub(crate) fn spawn_headless_capped(
    dir: &Path,
    args: &[&str],
    address_space: libc::rlim_t,
) -> Daemon {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(afkd_path());
    clear_layout_env(&mut cmd)
        .current_dir(dir)
        .envs(home_env(dir))
        .env("MALLOC_ARENA_MAX", "1")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the closure runs in the forked child before `execve`, so it must be
    // async-signal-safe — `setrlimit` is. It never touches the parent's memory.
    unsafe {
        cmd.pre_exec(move || {
            let limit = |resource, value| {
                let bound = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                match libc::setrlimit(resource, &raw const bound) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            };
            limit(libc::RLIMIT_AS, address_space)?;
            limit(libc::RLIMIT_CORE, 0)
        });
    }
    arm_pdeathsig(&mut cmd);
    Daemon::new(cmd.spawn().expect("spawn afkd (headless, capped)"))
}

/// A headless daemon whose **stderr is streamed** line-by-line into a shared buffer while
/// it runs, so a test can block on an emitted **line** as an ordering barrier instead of a
/// fixed sleep. Two orderings need this — neither leaves an on-disk sentinel to
/// [`wait_for`]:
///
/// - **Handler installed.** The daemon prints `supervising N service(s)` only *after* its
///   SIGINT/SIGTERM handler is installed; a test whose service never runs (so has no
///   marker to wait on) blocks on that line before its first signal, so the signal is
///   caught by the handler rather than taking SIGINT's default (terminate) disposition.
/// - **Draining.** On the first interrupt the supervisor prints `Press interrupt again to
///   force quit.`; a double-interrupt test blocks on it before the second signal, so the
///   two arrive as *distinct* interrupt events — a fixed inter-signal gap only papers over
///   the OS/`signal-hook` coalescing this barrier removes.
///
/// stdout stays piped and is folded back together with the streamed stderr at exit by
/// [`reap`](StreamingDaemon::reap). The inner [`Daemon`] still guards the child on drop, so
/// a panicking test before `reap` does not leak the daemon.
pub(crate) struct StreamingDaemon {
    child: Daemon,
    stderr: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
}

impl StreamingDaemon {
    /// Sends `signum` to the daemon (the [`signal_child`] shape, for a streaming spawn).
    pub(crate) fn signal(&self, signum: libc::c_int) {
        signal_child(&self.child, signum);
    }

    /// Blocks until the daemon's streamed stderr contains `needle`, up to `budget` — the
    /// ordering barrier that replaces a fixed sequencing sleep. Returns whether it
    /// appeared. The 20 ms cadence is only how often the shared buffer is re-inspected,
    /// never a settle delay (the reader thread fills it independently).
    pub(crate) fn wait_for_stderr_line(&self, needle: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            if String::from_utf8_lossy(&self.stderr.lock().expect("stderr buffer")).contains(needle)
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the daemon to exit within `budget`, collecting its output — the
    /// [`wait_or_kill`] shape for a streaming spawn. stderr was streamed out of the child
    /// (so `wait_with_output` sees none), so the streamed bytes are folded back into the
    /// returned [`Output`] and its callers' `stderr` diagnostics still read.
    pub(crate) fn reap(mut self, budget: Duration) -> Output {
        let child = Daemon::into_child(self.child);
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        let mut out = if let Ok(res) = rx.recv_timeout(budget) {
            res.expect("collect child output")
        } else {
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
            panic!("afkd (pid {pid}) did not exit within {budget:?}");
        };
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        out.stderr
            .clone_from(&self.stderr.lock().expect("stderr buffer"));
        out
    }
}

/// [`spawn_headless`], but streaming the daemon's stderr into a [`StreamingDaemon`] so a
/// test can block on an emitted line (the graceful-stop notice / the supervising banner)
/// as an ordering barrier instead of a fixed sleep.
pub(crate) fn spawn_headless_streaming(dir: &Path, args: &[&str]) -> StreamingDaemon {
    spawn_headless_streaming_with_env(dir, args, &[])
}

/// [`spawn_headless_streaming`] with `extra_env`, the streaming counterpart of
/// [`spawn_headless_with_env`].
pub(crate) fn spawn_headless_streaming_with_env(
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> StreamingDaemon {
    let mut daemon = spawn_headless_with_env(dir, args, extra_env);
    // Take the child's stderr pipe so a reader thread can drain it live; `reap` folds the
    // accumulated bytes back into the collected `Output`.
    let mut pipe = daemon.stderr.take().expect("headless stderr is piped");
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let reader_buf = Arc::clone(&stderr);
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break, // EOF (child exited) or a read error: end the thread.
                Ok(n) => reader_buf
                    .lock()
                    .expect("stderr buffer")
                    .extend_from_slice(&buf[..n]),
            }
        }
    });
    StreamingDaemon {
        child: daemon,
        stderr,
        reader: Some(reader),
    }
}

/// The graceful-stop notice the headless supervisor prints to stderr on the **first**
/// interrupt (`supervisor.rs`), the barrier a double-interrupt test blocks on before its
/// second signal so the two arrive as distinct interrupt events.
pub(crate) const DRAIN_NOTICE: &str = "Press interrupt again to force quit.";

/// The banner the headless daemon prints to stderr **after** its signal handler is
/// installed (`headless.rs`), the barrier a never-running test blocks on before its first
/// signal so the signal is caught rather than taking SIGINT's default disposition.
pub(crate) const SUPERVISING_BANNER: &str = "supervising";

/// The headless run/observe/signal cycle: spawn a bare `afkd args…` (the console
/// supervisor), wait until `sentinel` appears — proving a run completed its
/// observable work — then send `signum` (SIGINT/SIGTERM) to drain it and collect the
/// output. The shared engine behind [`run_observing`] and friends. Panics if the
/// sentinel never appears within ten seconds.
pub(crate) fn run_observing_headless(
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

/// Polls for `path` to exist, up to `budget`. Returns whether it appeared.
pub(crate) fn wait_for(path: &Path, budget: Duration) -> bool {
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

/// Waits for `child` to exit within `budget`, collecting its output. If it does
/// not, SIGKILL it and panic — so a stuck supervisor fails the test loudly
/// instead of hanging the test binary forever.
pub(crate) fn wait_or_kill(child: Daemon, budget: Duration) -> Output {
    let child = Daemon::into_child(child);
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    if let Ok(res) = rx.recv_timeout(budget) {
        res.expect("collect child output")
    } else {
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        panic!("afkd (pid {pid}) did not exit within {budget:?}");
    }
}

/// The canonical run/observe/drain cycle: spawn a bare `afkd`, wait until `sentinel`
/// (relative to `dir`) appears — proving a run completed its observable work — then
/// `SIGINT` for a graceful drain and return the collected output. Panics if the
/// sentinel never appears within ten seconds.
pub(crate) fn run_observing(dir: &Path, sentinel: &str) -> Output {
    run_observing_headless(dir, &[], sentinel, libc::SIGINT)
}

/// The bare `afkd` run/observe/drain cycle with each `(name, value)` of `extra_env` set
/// **on the child** — never through `std::env::set_var`, so parallel tests cannot race
/// over the axis. The scheduled (`daily`/`hourly`) tests set `AFKD_FAKE_NOW` this way, an
/// RFC-3339 instant that positions the binary's calendar just before a boundary, so a
/// wall-clock trigger runs without real time passing (the seam in
/// `crates/system/src/wallclock.rs`). Waits for `sentinel` (10s), sends `SIGINT`, and
/// asserts the sentinel appeared — the same contract as [`run_observing`], with the extra
/// env added.
pub(crate) fn run_observing_with_env(
    dir: &Path,
    extra_env: &[(&str, &str)],
    sentinel: &str,
) -> Output {
    let child = spawn_headless_with_env(dir, &[], extra_env);
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    // `SIGINT` begins the graceful drain (ADR-0026); the supervisor drains → exit 0.
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The per-run transcripts a service left under `<root>/.local/state/afkd/runs/<service>/`
/// (ADR-0050 §3): the `run.log` inside each run's scratch dir. Empty when the service
/// never ran a body; every supervised run writes it, headless or interactive (the
/// tee rides the run path, not just `-i`).
///
/// Matches that one filename at that one level of nesting, never a glob: an agent is
/// free to write its own `.log` files into its scratch dir, and they are not run logs.
///
/// Sorted by path only so panic output is stable: that order is **not** chronological
/// (a same-second collision appends a `-<millis>` suffix to the run dir's name), and a
/// service's `init`/`cleanup` bodies mint run dirs of their own. Assert **existentially**
/// over the returned logs, never by index or count.
pub(crate) fn run_logs(root: &Path, service: &str) -> Vec<PathBuf> {
    let runs = runs_root(root).join(service);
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

/// The `trace.jsonl` paths under every attempt dir of `service` (ADR-0068), the trace
/// sibling of [`run_logs`]. Existential like `run_logs`: a service's later polls may mint
/// extra run dirs, so callers `find` the attempt that did the work rather than index.
pub(crate) fn run_traces(root: &Path, service: &str) -> Vec<PathBuf> {
    let runs = runs_root(root).join(service);
    let Ok(entries) = std::fs::read_dir(&runs) else {
        return Vec::new();
    };
    let mut traces: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path().join("trace.jsonl"))
        .filter(|p| p.is_file())
        .collect();
    traces.sort();
    traces
}

/// The tree afk narrated on `stderr`: from its root line, `root`, to where its own `afk: `
/// lines begin. None of its lines is stamped or tagged, nor holds what the tagged narration
/// put there.
pub(crate) fn narration_tree<'a>(stderr: &'a str, root: &str) -> Vec<&'a str> {
    let tree: Vec<&str> = stderr
        .lines()
        .skip_while(|line| *line != root)
        .take_while(|line| !line.starts_with("afk: ") && !line.starts_with("afkd: "))
        .collect();
    for line in &tree {
        assert!(
            !line.starts_with(|c: char| c.is_ascii_digit() || c == '['),
            "a stamp or a tag: {line:?}"
        );
        for banned in ["run_agent", "::", "prompt=", "StructuredOutput"] {
            assert!(!line.contains(banned), "{banned} in {line:?}");
        }
        assert!(
            !line
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == "tok"),
            "{line:?}"
        );
    }
    tree
}

/// Reads a produced artifact (relative to `dir`), trimmed of trailing newline.
pub(crate) fn read_trimmed(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .trim_end()
        .to_owned()
}

/// A realistic proto 2 provider manifest (reference §13.3): a handle type, a claiming main
/// trigger kind with a required credential, a required team and a list-typed filter, whose
/// `on_run` and post-run `on_done` slots are each passed the issue; a worker kind; and two
/// actions taking the issue first — one with a named-only list, one bare. The shape a real
/// out-of-tree provider ships, not a one-key placeholder.
///
/// Shared rather than copied, because two suites assert about the *same* plugin from
/// opposite ends: `e2e_plugins.rs` hand-places it and checks that discovery finds it, and
/// `e2e_install.rs` drives `afk install` over it and checks the listing that follows. A
/// second copy would let the two drift and neither would notice.
///
/// `exec` names `<plugin dir>/afkd-linear`, which the sentinel tests make executable.
pub(crate) fn manifest() -> String {
    r#"
name = "linear"
version = "0.3.1"
proto = 2
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "afkd-linear"

[[handle]]
name = "Issue"
field = [ { name = "title", type = "str" } ]

[[kind]]
name = "linear"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "api_key"
  type = "str"
  required = true

  [[kind.setting]]
  name = "team"
  type = "str"
  required = true

  [[kind.setting]]
  name = "label"
  type = "list[str]"

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "issue", type = "Issue" } ]

  [[kind.slot]]
  name = "on_done"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "issue", type = "Issue" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

[[kind]]
name = "bot"
role = "worker"

  [[kind.setting]]
  name = "model"
  type = "str"

[[action]]
name = "comment"

  [[action.param]]
  name = "issue"
  type = "Issue"
  required = true

  [[action.param]]
  name = "text"
  type = "str"
  required = true

  [[action.param]]
  name = "label"
  type = "list[str]"
  named_only = true

[[action]]
name = "is_stale"

  [[action.param]]
  name = "issue"
  type = "Issue"
  required = true
"#
    .to_owned()
}

/// A realistic **conf-pack** manifest (ADR-0082 §8): no `exec`, no kinds —
/// the whole payload is the `.afk` files beside it. Shared by `e2e_install.rs` and
/// `e2e_self_uninstall.rs`, which both drive `afk install` over it.
pub(crate) fn conf_pack_manifest() -> String {
    r#"# afkd-notes — a working recipe for a note-taking board.
name = "notes"
version = "1.2.0"
proto = 2
shape = "conf-pack"
source = "https://github.com/example/afkd-notes"
"#
    .to_owned()
}

/// The two files the shared conf pack ships, as `(file name, body)` — package `notes`,
/// which a config loads with `import "@local/notes"` once it is installed.
///
/// Real config, not a placeholder: an agent and a service that sends to it, each in its
/// own file, so a file that is placed but never loaded fails rather than passing
/// vacuously. Identifiers are ASCII, so the multi-byte text rides in the strings.
pub(crate) const CONF_PACK_FILES: [(&str, &str); 2] = [
    (
        "agents.afk",
        "import \"ai:claude\"\n\nscribe :: agent(claude) {\n  timeout 5m\n  model   \"haiku\"\n}\n",
    ),
    (
        "services.afk",
        "import \"afkd\"; import \"svc:manual\"\n\nmeeting_notes :: service(manual) {\n  \
         description \"会議ノート — minutes\"\n  jail        unconfined\n\n  on_run proc(run: afkd.Run) {\n    _ = ask scribe(\"記録: note it\")\n  }\n}\n",
    ),
];

/// The installed-plugin root under a temp `$HOME` — `<config dir>/plugins` (ADR-0082 §9).
pub(crate) fn plugins_root(home: &Path) -> PathBuf {
    config_dir(home).join("plugins")
}

/// The manifest path of the plugin named `name` under a temp `$HOME`.
pub(crate) fn manifest_path(home: &Path, name: &str) -> PathBuf {
    plugins_root(home).join(name).join("afkd-plugin.toml")
}

/// Places a **poller** trigger plugin, `@local/inbox`, under `home`'s plugins root — where
/// `afk install` puts an unscoped plugin (reference §13.1): a proto 2 cousin of the guide's
/// `@local/inbox` (docs/plugins.md) with a slowed, never-draining poll, so a `◎ Checking`
/// window is watchable and a pool always has work.
///
/// A config imports it and writes `service(inbox)` under a service not named `inbox` (the
/// leaf is an imported name). Its `dir` setting names the directory it watches for `*.md`;
/// an empty `dir` answers every poll with no work. Two changes from the guide, both for the
/// tests that drive it:
/// - `poll` sleeps `poll_delay` before it looks — what a real tracker's list call costs —
///   so the check a beat takes is a dwell rather than a sub-frame blink;
/// - `finish` moves nothing, and each unit's `key` is unique per poll, so an item keeps
///   running and pool copies (or repeat polls) never collide in one claim journal.
///
/// The interpreter is the absolute `python3` the caller has already gated on
/// ([`python3_available`]).
pub(crate) fn plant_poller_plugin(home: &Path, poll_delay: Duration) {
    let dir = plugins_root(home).join("@local").join("inbox");
    write_poller_plugin(&dir, "inbox", poll_delay);
}

/// The poller plugin of [`plant_poller_plugin`] written into `dir`, its manifest named `name`:
/// `inbox` installs as `@local/inbox` from a path, `@acme/inbox` as itself from an index. The
/// source tree is the same either way, so a test can plant it where `afk install` or a joined
/// machine's index fetch will read it.
pub(crate) fn write_poller_plugin(dir: &Path, name: &str, poll_delay: Duration) {
    std::fs::create_dir_all(dir).expect("mk the plugin dir");
    std::fs::write(
        dir.join("afkd-plugin.toml"),
        format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
             source = \"https://example.com/afkd-inbox\"\nexec = \"afkd-inbox\"\n\
             \n[[handle]]\nname = \"Item\"\n\
             \n[[kind]]\nname = \"inbox\"\nrole = \"trigger\"\nmain = true\nclaims = true\n\
             \n  [[kind.setting]]\n  name = \"dir\"\n  type = \"str\"\n  required = true\n\
             \n  [[kind.slot]]\n  name = \"on_run\"\n  \
             param = [ {{ name = \"run\", type = \"afkd.Run\" }}, {{ name = \"item\", type = \"Item\" }} ]\n",
        ),
    )
    .expect("write the manifest");
    write_executable(
        &dir.join("afkd-inbox"),
        format!(
            r#"#!{python}
import json, os, pathlib, sys, time

def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

watched = None
polls = 0
for line in sys.stdin:
    request = json.loads(line)
    call = request["call"]
    if call == "hello":
        watched = pathlib.Path(request["settings"]["dir"]).expanduser()
        reply({{"ok": True, "proto": 2}})
    elif call == "poll":
        time.sleep({delay})
        polls += 1
        items = sorted(p for p in watched.glob("*.md") if not p.name.startswith("."))
        if not items:
            reply({{"fire": False}})
            continue
        item = items[0]
        reply({{"fire": True, "unit": {{
            "id": item.stem,
            "key": f"inbox:{{item.stem}}:{{os.getpid()}}:{{polls}}",
            "files": [{{"path": "task/README.md", "text": item.read_text()}}],
        }}}})
    elif call == "finish":
        reply({{"ok": True}})
"#,
            python = python3_path().display(),
            delay = poll_delay.as_secs_f64(),
        ),
    );
}

/// `@acme/steady`, a provider with one main trigger kind, `steady`, that never fires.
pub(crate) const STEADY_MANIFEST: &str = r#"name = "@acme/steady"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-steady"
exec = "afkd-steady"

[[handle]]
name = "Tick"

[[kind]]
name = "steady"
role = "trigger"
main = true
claims = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "tick", type = "Tick" } ]
"#;

/// `@acme/steady`'s executable: it answers `hello` and every poll with no work, and any other
/// call with `ok`.
pub(crate) const STEADY_EXEC: &str = r#"#!/bin/sh
while IFS= read -r request; do
  call=$(printf '%s\n' "$request" | sed -n 's/^{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    hello) printf '%s\n' '{"ok":true,"proto":2,"calls":[]}' ;;
    poll) printf '%s\n' '{"fire":false}' ;;
    *) printf '%s\n' '{"ok":true}' ;;
  esac
done
"#;

/// Installs `@acme/steady` under `home`'s plugins root: a plugin trigger that never fires, so
/// a service of its kind runs its `on_start` and then waits, and the trigger makes no run dir.
pub(crate) fn steady_trigger(home: &Path) {
    let steady = plugins_root(home).join("@acme/steady");
    std::fs::create_dir_all(&steady).expect("mk the provider's dir");
    std::fs::write(steady.join("afkd-plugin.toml"), STEADY_MANIFEST)
        .expect("the provider's manifest");
    write_executable(&steady.join("afkd-steady"), STEADY_EXEC);
}

/// Places a stand-in `@afkd/telegram` under `home`'s plugins root, so a config may name its
/// skill `@afkd/telegram/telegram`.
///
/// The real plugin lives in another repository, so this is a provider whose manifest is the
/// released `@afkd/telegram` one, the copy the plugin guide's fences are checked against, and
/// which carries the one skill: a `SKILL.md` that declares `python3`, and a stdlib-only
/// `send_message.py` with the real helper's name and contract. No executable is planted, since
/// discovery never stats the manifest's `exec` and no test config imports the plugin. The
/// helper reads `TELEGRAM_API_URL`, `TELEGRAM_BOT_TOKEN` and `TELEGRAM_CHAT_ID`, exits 1
/// naming the first one unset before any request, so it never reaches the real Bot API, and
/// POSTs `{"chat_id", "text"}`, its one argument as the text, to
/// `<TELEGRAM_API_URL>/bot<token>/sendMessage`. It prints the real helper's
/// `send_message.py: sent message <id> to chat <chat>`, the id read from the reply's
/// `result.message_id`. Its shebang is the real helper's `/usr/bin/env python3`, so planting it
/// needs no `python3`; a test that runs it gates on [`python3_available`] and calls it through
/// [`python3_path`].
pub(crate) fn plant_telegram_plugin(home: &Path) {
    let dir = plugins_root(home).join("@afkd").join("telegram");
    let skill = dir.join("skills").join("telegram");
    std::fs::create_dir_all(&skill).expect("mk the skill dir");
    std::fs::write(
        dir.join("afkd-plugin.toml"),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../lang/src/fence/telegram.toml"
        )),
    )
    .expect("write the manifest");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: telegram\ndescription: Talk in the run's Telegram chat — 会話.\n\
         requires-executables: [python3]\n---\n\nRun `send_message.py TEXT` to send a text.\n",
    )
    .expect("write SKILL.md");
    write_executable(
        &skill.join("send_message.py"),
        r#"#!/usr/bin/env python3
import json, os, sys, urllib.request

env = {}
for name in ("TELEGRAM_API_URL", "TELEGRAM_BOT_TOKEN", "TELEGRAM_CHAT_ID"):
    if not os.environ.get(name):
        sys.exit(f"send_message.py: {name} is not set")
    env[name] = os.environ[name]
url = f"{env['TELEGRAM_API_URL'].rstrip('/')}/bot{env['TELEGRAM_BOT_TOKEN']}/sendMessage"
body = json.dumps({"chat_id": env["TELEGRAM_CHAT_ID"], "text": sys.argv[1]}).encode()
request = urllib.request.Request(url, data=body, method="POST")
request.add_header("Content-Type", "application/json")
with urllib.request.urlopen(request, timeout=10) as response:
    reply = json.load(response)
print(f"send_message.py: sent message {reply['result']['message_id']} to chat {env['TELEGRAM_CHAT_ID']}")
"#,
    );
}

/// The fenced block a published page marks `<!-- example: NAME -->`, without its fence
/// lines and with a trailing newline — the doc-driven suites' one extractor.
///
/// Keyed on the marker rather than on an ordinal, so re-ordering a page's examples moves
/// nothing here, and **panics** when the marker is absent or the fence is empty: an
/// example whose marker changes has to redden the test that copied it, never silently skip it.
pub(crate) fn doc_example(doc: &str, name: &str) -> String {
    afkd_lang::fence::doc_example(doc, name).unwrap_or_else(|err| panic!("{err}"))
}

/// Every `<!-- example: NAME -->` marker a page carries, in page order — so a suite can
/// prove it copied **all** of them rather than the ones it happened to name.
pub(crate) fn doc_example_names(doc: &str) -> Vec<String> {
    doc.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("<!-- example: ")?;
            Some(rest.strip_suffix(" -->")?.to_owned())
        })
        .collect()
}

/// A fresh bin dir holding a `+x` `#!/bin/sh … exit 0` stub for each `name` — the
/// probe accepts any exit status as "ran" (ADR-0044), and the `/bin/sh` shebang is
/// resolved absolutely, so the stub runs under a `PATH` restricted to this dir.
///
/// Also the way a test proves something happens with a **scrubbed** `PATH`: a dir holding
/// only `git` is a host with no compiler on it.
pub(crate) fn bin_dir_with_stubs(names: &[&str]) -> TempDir {
    let bin = TempDir::new().expect("tempdir for a stub PATH");
    for name in names {
        write_executable(&bin.path().join(name), "#!/bin/sh\nexit 0\n");
    }
    bin
}

/// Plants `body` at `path` as a `0755` executable that no process holds open for writing.
///
/// Linux refuses to exec a file some process holds open for writing (`ETXTBSY`), and a
/// parallel test's fork inherits every descriptor this process has open until the child
/// execs. So a child `sh` writes the file, never a descriptor of this process, into a fresh
/// inode renamed over `path`. Once that child is reaped nothing holds the file open, and an
/// old file at `path` that a fork may still hold is replaced rather than rewritten.
pub(crate) fn write_executable(path: &Path, body: impl AsRef<[u8]>) {
    let mut child = plant_command(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn sh to plant an executable");
    child
        .stdin
        .take()
        .expect("the planting sh's stdin")
        .write_all(body.as_ref())
        .expect("pipe the executable's body to sh");
    let status = child.wait().expect("wait for the planting sh");
    assert!(
        status.success(),
        "planting {} failed: {status}",
        path.display()
    );
}

/// The permission bits of the file at `path`.
pub(crate) fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .expect("stat the file")
        .permissions()
        .mode()
        & 0o777
}

/// Accepts one connection on `listener` within 10 s, such as the one a tool proxy makes.
pub(crate) fn accept_within(listener: &UnixListener) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("make the listener non-blocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the tool proxy never connected");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("accept the tool proxy: {err}"),
        }
    }
}

/// Copies the executable `from` to `to` the way [`write_executable`] plants one.
pub(crate) fn copy_executable(from: &Path, to: &Path) {
    let source = std::fs::File::open(from)
        .unwrap_or_else(|err| panic!("open {} to copy it: {err}", from.display()));
    let status = plant_command(to)
        .stdin(source)
        .status()
        .expect("run sh to plant an executable");
    assert!(
        status.success(),
        "planting {} failed: {status}",
        to.display()
    );
}

/// The child that writes its stdin to `path` as an executable, for [`write_executable`] and
/// [`copy_executable`]. The path is the script's `$1`, never spliced into it.
fn plant_command(path: &Path) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"cat > "$1.part" && chmod 755 "$1.part" && mv -f "$1.part" "$1""#,
        "sh",
    ])
    .arg(path);
    cmd
}

/// Turns `dir` into a git repository with one commit holding whatever is already in it, so a
/// `file://` clone of it succeeds. [`git_init_repo`]'s twin, without the seed file — a
/// plugin source tree is committed exactly as the author wrote it.
pub(crate) fn git_repo(dir: &Path) {
    git_init(dir);
    git_commit(dir, "the plugin");
}

/// An empty repository at `dir`, with the identity a commit needs.
fn git_init(dir: &Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "e2e@example.com"]);
    git(dir, &["config", "user.name", "e2e"]);
}

/// Commits whatever has changed in `dir` — how a test gives a **clone** something new to
/// fetch, the way rewriting a manifest does for a local path.
pub(crate) fn git_commit(dir: &Path, message: &str) {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// One `git` invocation in `dir`, silenced, asserting it succeeded.
fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "git {args:?} failed");
}

/// Whether `git` is on PATH (a test that needs a repo skips loudly if it is not).
pub(crate) fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether `bwrap` is on PATH (the sandbox-nesting suite skips loudly if it is
/// not — the `git_available` idiom, so a `bwrap`-less host stays green). Only a
/// cheap PATH probe; whether a confined run can actually *execute* here (userns may
/// be denied) is the stronger [`sandbox_confinement_usable`] gate.
pub(crate) fn bwrap_available() -> bool {
    Command::new("bwrap")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A **preflight probe**: can a confined run actually execute on this host? Spawns
/// the real binary against [`confinement_probe_config`] (network [], `/usr` and `/etc`
/// read-only) whose guarded body touches a marker, and returns whether the marker appears
/// within a short budget, then quits. Unlike [`bwrap_available`] (a mere PATH probe), this
/// is the honest gate for the confined tests: it also skips when `bwrap` is *present* but
/// unprivileged user namespaces are denied (the nested-sandbox CI case
/// `live_bwrap_confinement.rs` guards). Non-panicking — it returns a bool and does not use
/// `run_observing`'s asserts, so a denied-userns host degrades to a loud skip, not a failure.
pub(crate) fn sandbox_confinement_usable() -> bool {
    sandbox_confinement_usable_within(Duration::from_secs(5))
}

/// [`sandbox_confinement_usable`] with `budget` for the marker to appear, for a caller that
/// probes on a host the full suite loads, where five seconds can run out on a host that
/// confines fine.
pub(crate) fn sandbox_confinement_usable_within(budget: Duration) -> bool {
    let dir = dir_with_config("");
    std::fs::write(daemon_afk(dir.path()), confinement_probe_config(dir.path()))
        .expect("write the probe config");
    let child = spawn_headless(dir.path(), &[]);
    let appeared = wait_for(&dir.path().join(DONE), budget);
    signal_child(&child, libc::SIGINT);
    let _ = wait_or_kill(child, Duration::from_secs(10));
    appeared
}

/// Whether a `bwrap` can start another `bwrap`, as a jail inside a jail needs. Skips loudly when
/// it cannot.
pub(crate) fn nests() -> bool {
    let confine = ["--die-with-parent", "--unshare-pid", "--unshare-uts"];
    let nested = Command::new("bwrap")
        .args(confine)
        .args(["--ro-bind", "/", "/", "--"])
        .arg("bwrap")
        .args(confine)
        .args(["--ro-bind", "/", "/", "--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !nested {
        eprintln!(
            "SKIP nested jails: `bwrap` cannot start `bwrap` here, so no jail can start inside \
             a jail."
        );
    }
    nested
}

/// The config behind [`sandbox_confinement_usable`], for the run dir `home`.
///
/// The probe confines through the service-level `jail` setting, not `jailed`: a
/// config whose only jail use is a `jailed` block gets no confinement backend today, so that
/// shape would fail closed on every host and silently skip every gated test. The setting
/// confines the whole slot, guard included, so `home` — the run's cwd, where the marker
/// lands — is bound read-write and named as an absolute `work_dir`, or `touch` would fail
/// inside the sandbox and the probe would report "unusable" on a host that is fine.
/// `e2e_sandbox` validates this text clean, so a shape mistake here reddens a test instead
/// of turning the gated ones into skips.
pub(crate) fn confinement_probe_config(home: &Path) -> String {
    let home = home.display();
    format!(
        r#"import "afkd"; import "svc:interval"

locked :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{home}" ]
}}

worker :: service(interval) {{
  every    100ms
  work_dir "{home}"
  jail     locked

  on_run proc(_run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#
    )
}

/// Whether `python3` is on PATH (a skill-helper test skips loudly if it is
/// not — the `git_available` idiom, so a python-less CI image stays green).
pub(crate) fn python3_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The absolute path to the first `python3` on `PATH`. A skill-helper test
/// invokes the interpreter **by absolute path** so the child's own `PATH` can be
/// set independently (e.g. a stub `git` present, or an empty dir so `git` is
/// absent) without disturbing how python itself is located. Panics if none
/// resolves — callers gate on [`python3_available`] first.
pub(crate) fn python3_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH (gate on python3_available first)")
}

/// Turns `dir` into a git repo with one commit, so `HEAD` exists for
/// `in_worktree HEAD`. Commits whatever already lives in `dir` (the seeded
/// config plus a seed file).
pub(crate) fn git_init_repo(dir: &Path) {
    git_init(dir);
    std::fs::write(dir.join("seed.txt"), "seed\n").expect("write seed");
    git_commit(dir, "seed");
}

/// A loopback stand-in for the plugin name index on afkd.sh (ADR-0082 §11), which keeps
/// answering and **counts** every request that reaches it.
///
/// Shared by `e2e_plugin_docs.rs`, which serves the guide's documented index entry, and
/// `e2e_cloud_link.rs`, whose daemons install the plugins it lists.
///
/// The counter is the point. "A daemon on its own files never asks the index" is a claim
/// about an *absence*, and a one-shot server proves nothing about one: what it takes is a
/// server that was up, was reachable, and still saw zero. Stopped by its own [`Drop`], so
/// no thread outlives the test.
pub(crate) struct IndexServer {
    /// The URL to point `AFKD_PLUGIN_INDEX_URL` at.
    pub(crate) url: String,
    /// The port, so [`Drop`] can wake the accept.
    port: u16,
    /// Requests that reached the listener.
    hits: Arc<AtomicUsize>,
    /// Set by [`Drop`] before the wake-up connection.
    stop: Arc<AtomicBool>,
    /// The accept loop.
    server: Option<JoinHandle<()>>,
}

impl IndexServer {
    /// How many requests have arrived so far.
    pub(crate) fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for IndexServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // `accept` blocks, so the flag alone would never be read. One connection wakes it.
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// Serves `body` as `/plugins.json` on loopback, as the deployed site serves it.
pub(crate) fn serve_index(body: &str) -> IndexServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let payload = body.to_owned();
    let (counter, flag) = (Arc::clone(&hits), Arc::clone(&stop));
    let server = std::thread::spawn(move || {
        while let Ok((mut socket, _)) = listener.accept() {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            counter.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request);
            let _ = socket.write_all(head.as_bytes());
            let _ = socket.write_all(payload.as_bytes());
            let _ = socket.flush();
        }
    });
    IndexServer {
        url: format!("http://127.0.0.1:{port}/plugins.json"),
        port,
        hits,
        stop,
        server: Some(server),
    }
}
