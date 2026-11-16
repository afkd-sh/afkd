//! The companion supervisor: one child per installed companion, and per configuration on a daemon
//! running several, kept alive, told where the control socket is, and ended on the way down. Each
//! is told its install name, whatever configuration it runs under. Installing a companion is the
//! opt-in. One line in, one line out, then afkd says nothing more: the child's work is on the
//! control socket, as any `afkd top` client, so a companion costs no new protocol surface. The
//! socket and the plugin's state directory cross as data, so a companion never re-derives the
//! home precedence.
//!
//! ```text
//! → {"call":"hello","proto":2,"name":"@acme/webui","socket":"…/sock","settings":{"port":8770},
//!      "state_dir":"…/plugin-state/@acme/webui"}
//! ← {"ok":true,"proto":2}
//! ```
//!
//! After the handshake both streams are the debug channel, pumped into the daemon log under
//! the plugin's tag. A child that exits restarts on a doubling backoff, reset once it stays up
//! for [`Limits::survival`], and is parked after [`FAILURE_BOUND`] straight failures rather
//! than restarted forever; a reload that changes its settings re-arms it. Shutdown closes
//! stdin first, the companion's signal to close down, then ends its group after a grace, per
//! companion and serially. The `live` lock is never held across a join, which would deadlock
//! against a thread reaching for it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use afkd_engine::clock::WaitOutcome;
use afkd_engine::process::ProcessGroups;
use afkd_engine::sandbox::SandboxStack;
use afkd_engine::sync::{lock, StopToken};
use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};
use afkd_wire::millis_or;
use afkd_wire::proto::MAX_LINE;

use crate::DaemonLog;
use afkd_plugin_host::plugins::ensure_state_dir;
use afkd_plugin_host::plugintrigger::{spawn_framer, ReplyLine};

/// The one call this protocol makes.
const HELLO: &str = "hello";

/// How many consecutive failures without a survival between them park a companion: a
/// silently absent web UI is bad, a log line every minute forever worse.
const FAILURE_BOUND: u32 = 5;

/// The timings the supervisor runs on, constructor arguments so the restart test injects
/// milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// How long the `hello` reply may take, the trigger protocol's per-call 60 s.
    pub(crate) call_deadline: Duration,
    /// The first wait after a child exits, doubled on each further failure.
    pub(crate) backoff_base: Duration,
    /// The ceiling the doubling stops at: a web UI whose port is taken must not fork-bomb,
    /// and one an OOM sweep killed must still come back.
    pub(crate) backoff_ceiling: Duration,
    /// How long a child must stay up to count as a success, resetting the failures and the
    /// backoff.
    pub(crate) survival: Duration,
    /// How long a child gets, after its stdin closes, before its group is ended.
    pub(crate) stdin_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            call_deadline: Duration::from_secs(60),
            backoff_base: Duration::from_secs(1),
            backoff_ceiling: Duration::from_secs(60),
            survival: Duration::from_secs(60),
            stdin_grace: Duration::from_secs(5),
        }
    }
}

impl Limits {
    /// The production limits, each overridable from the environment for the tests only: not
    /// operator knobs, so a malformed value falls back rather than refusing a daemon.
    pub(crate) fn from_env() -> Self {
        let base = Self::default();
        let ms = |key: &str, fallback: Duration| millis_or(std::env::var(key).ok(), fallback);
        Self {
            call_deadline: ms("AFKD_COMPANION_CALL_MS", base.call_deadline),
            backoff_base: ms("AFKD_COMPANION_BACKOFF_MS", base.backoff_base),
            backoff_ceiling: ms("AFKD_COMPANION_CEILING_MS", base.backoff_ceiling),
            survival: ms("AFKD_COMPANION_SURVIVAL_MS", base.survival),
            stdin_grace: ms("AFKD_COMPANION_GRACE_MS", base.stdin_grace),
        }
    }
}

/// Where one companion's restart policy stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Restarts {
    failures: u32,
    backoff: Duration,
}

/// What the supervisor does once a run of the child has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterRun {
    /// Waits this long, then spawns again.
    RestartIn(Duration),
    /// Stops restarting, having failed this many times in a row.
    Park(u32),
}

impl Restarts {
    /// A freshly started companion's state.
    fn new(limits: &Limits) -> Self {
        Self {
            failures: 0,
            backoff: limits.backoff_base,
        }
    }

    /// Folds one ended run in and say what happens next. Only `survived` resets the counters,
    /// or a child crash-looping every 200 ms would never park.
    fn after(&mut self, survived: bool, limits: &Limits) -> AfterRun {
        if survived {
            self.failures = 0;
            self.backoff = limits.backoff_base;
        } else {
            self.failures += 1;
        }
        if self.failures >= FAILURE_BOUND {
            return AfterRun::Park(self.failures);
        }
        let waiting = self.backoff;
        self.backoff = (self.backoff * 2).min(limits.backoff_ceiling);
        AfterRun::RestartIn(waiting)
    }
}

/// One configured companion, resolved per start or reload. [`PartialEq`] is the reload's whole
/// diff, `settings` compared by value, so `refresh 1m` against `refresh 60s` is no change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompanionSpec {
    /// The companion's name: its install name, `@scope/name`, under its configuration when it
    /// runs one's, `develop/@acme/webui`.
    pub(crate) name: String,
    /// The program to spawn, joined onto the plugin's directory.
    pub(crate) exec: PathBuf,
    /// The plugin's directory, the child's working directory.
    pub(crate) dir: PathBuf,
    /// The plugin protocol `hello` speaks.
    pub(crate) proto: u32,
    /// Its `plugins/@scope/name.afk`, typed by its manifest, defaults filled.
    pub(crate) settings: serde_json::Value,
    /// The plugin's state directory, made before each start and handed over in `hello`; with
    /// none, afkd's state directory could not be named and the start fails.
    pub(crate) state_dir: Option<PathBuf>,
}

/// What one reconcile did, for the reload's detail lines.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Reconciled {
    /// Companions newly installed.
    pub(crate) started: Vec<String>,
    /// Companions no longer installed.
    pub(crate) stopped: Vec<String>,
    /// Companions whose settings changed by value.
    pub(crate) restarted: Vec<String>,
}

/// The running companion set: one supervision thread per installed companion.
pub(crate) struct Companions {
    /// The control socket the daemon just bound, handed to every child as data.
    socket: PathBuf,
    /// The one spawn chokepoint.
    groups: Arc<ChildProcessGroups>,
    /// A companion has no service, so the daemon log is its sink.
    daemon: Arc<DaemonLog>,
    limits: Limits,
    /// The live set by plugin name. Never locked across a join.
    live: Mutex<HashMap<String, Live>>,
}

/// One live companion's handles, held by the set and never by its own thread.
struct Live {
    /// What it was started from, for the reload to compare.
    spec: CompanionSpec,
    /// The tracked group's token, `plugin:<name>`, so the forced-shutdown reap finds it.
    token: String,
    /// Flipped to tell the supervision thread to stop restarting.
    stop: StopToken,
    /// Flipped by the supervision thread on its way out, so a stop can wait with a timeout
    /// rather than on a `join`.
    done: StopToken,
    /// The child's write half; dropping it is the shutdown signal.
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    thread: JoinHandle<()>,
}

impl Companions {
    /// An empty set bound to the socket every child will be told about.
    pub(crate) fn new(
        socket: &Path,
        groups: &Arc<ChildProcessGroups>,
        daemon: &Arc<DaemonLog>,
        limits: Limits,
    ) -> Self {
        Self {
            socket: socket.to_path_buf(),
            groups: Arc::clone(groups),
            daemon: Arc::clone(daemon),
            limits,
            live: Mutex::new(HashMap::new()),
        }
    }

    /// Starts one companion; a name already live is left alone, since a second child under
    /// one name would leave the first untracked.
    pub(crate) fn start(&self, spec: CompanionSpec) {
        let mut live = lock(&self.live);
        if live.contains_key(&spec.name) {
            return;
        }
        let token = format!("plugin:{}", spec.name);
        let stop = StopToken::new();
        let done = StopToken::new();
        let stdin = Arc::new(Mutex::new(None));
        let supervision = Supervision {
            spec: spec.clone(),
            socket: self.socket.clone(),
            token: token.clone(),
            groups: Arc::clone(&self.groups),
            daemon: Arc::clone(&self.daemon),
            limits: self.limits,
            stop: stop.clone(),
            done: done.clone(),
            stdin: Arc::clone(&stdin),
        };
        let thread = thread::spawn(move || supervision.run());
        live.insert(
            spec.name.clone(),
            Live {
                spec,
                token,
                stop,
                done,
                stdin,
                thread,
            },
        );
    }

    /// Stops every companion: the entries leave the map under the lock, which is released
    /// before any child is touched.
    pub(crate) fn stop_all(&self) {
        let entries: Vec<Live> = std::mem::take(&mut *lock(&self.live))
            .into_values()
            .collect();
        for entry in entries {
            self.end(entry);
        }
    }

    /// Stops the one companion `name`, if it is live.
    fn stop_one(&self, name: &str) {
        let entry = lock(&self.live).remove(name);
        if let Some(entry) = entry {
            self.end(entry);
        }
    }

    /// Brings the live set in line with `specs`: starts the new, stops the gone, and restarts only
    /// what changed by value. A restart re-arms a parked companion, whose thread has already
    /// returned.
    pub(crate) fn reconcile(&self, specs: Vec<CompanionSpec>) -> Reconciled {
        let held: HashMap<String, CompanionSpec> = lock(&self.live)
            .iter()
            .map(|(name, entry)| (name.clone(), entry.spec.clone()))
            .collect();
        let out = diff(&held, &specs);
        for name in &out.stopped {
            self.stop_one(name);
        }
        for name in &out.restarted {
            self.stop_one(name);
        }
        for spec in specs {
            if out.started.contains(&spec.name) || out.restarted.contains(&spec.name) {
                self.start(spec);
            }
        }
        out
    }

    /// Ends one companion: closes its stdin, gives it the grace, then ends its group and joins.
    /// The group kill is unconditional and unblocks the thread's `wait`, so the `join` cannot
    /// hang.
    fn end(&self, entry: Live) {
        let Live {
            spec,
            token,
            stop,
            done,
            stdin,
            thread,
        } = entry;
        stop.stop();
        // A parked companion has no child and never sees an EOF; read that before the wait,
        // so the line does not report a clean goodbye.
        let already_gone = done.is_stopped();
        // EOF on stdin, so a cooperative companion closes down before anything is signalled.
        drop(lock(&stdin).take());
        let how = match (already_gone, done.wait_timeout(self.limits.stdin_grace)) {
            (true, _) => "was not running".to_owned(),
            (false, WaitOutcome::Interrupted) => "eof".to_owned(),
            (false, WaitOutcome::Elapsed) => {
                format!("killed after {:?}", self.limits.stdin_grace)
            }
        };
        self.groups.kill_group_now(&token);
        let _ = thread.join();
        self.daemon.companion(&spec.name, "stopped", Some(&how));
    }
}

/// The panic-unwind backstop: no companion outlives the daemon.
impl Drop for Companions {
    fn drop(&mut self) {
        for entry in lock(&self.live).values() {
            entry.stop.stop();
            self.groups.kill_group_now(&entry.token);
        }
    }
}

/// The three-way diff a reconcile applies, over values alone: config only starts, live only
/// stops, both restarts iff the spec differs. Sorted, so the reload narrates a stable order.
fn diff(held: &HashMap<String, CompanionSpec>, specs: &[CompanionSpec]) -> Reconciled {
    let mut out = Reconciled::default();
    let named: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
    for name in held.keys() {
        if !named.contains(&name.as_str()) {
            out.stopped.push(name.clone());
        }
    }
    for spec in specs {
        match held.get(&spec.name) {
            Some(running) if running == spec => {}
            Some(_) => out.restarted.push(spec.name.clone()),
            None => out.started.push(spec.name.clone()),
        }
    }
    out.stopped.sort();
    out.started.sort();
    out.restarted.sort();
    out
}

/// Everything one supervision thread owns. Not a handle on [`Companions`]: the thread never
/// touches the live map, which is what makes a stop's take-then-join ordering sufficient.
struct Supervision {
    spec: CompanionSpec,
    socket: PathBuf,
    token: String,
    groups: Arc<ChildProcessGroups>,
    daemon: Arc<DaemonLog>,
    limits: Limits,
    stop: StopToken,
    done: StopToken,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
}

impl Supervision {
    /// Spawns, greets, pumps and restarts until stopped or parked.
    fn run(self) {
        let mut restarts = Restarts::new(&self.limits);
        while !self.stop.is_stopped() {
            let started = Instant::now();
            let survived = match self.attempt() {
                Ok(ended) => {
                    if self.stop.is_stopped() {
                        break;
                    }
                    self.daemon
                        .companion(&self.spec.name, "exited", Some(&ended));
                    started.elapsed() >= self.limits.survival
                }
                Err(problem) => {
                    if self.stop.is_stopped() {
                        break;
                    }
                    self.daemon
                        .companion(&self.spec.name, "start failed", Some(&problem));
                    false
                }
            };
            match restarts.after(survived, &self.limits) {
                AfterRun::Park(failures) => {
                    self.daemon.companion(
                        &self.spec.name,
                        "parked",
                        Some(&format!(
                            "{failures} consecutive failures with no {:?} of uptime between \
                             them; a reload re-arms it",
                            self.limits.survival
                        )),
                    );
                    break;
                }
                AfterRun::RestartIn(waiting) => {
                    self.daemon.companion(
                        &self.spec.name,
                        "restarting",
                        Some(&format!("in {waiting:?}")),
                    );
                    if self.stop.wait_timeout(waiting) == WaitOutcome::Interrupted {
                        break;
                    }
                }
            }
        }
        self.done.stop();
    }

    /// One run of the child, to its end. `Err` is a start failure, its group already ended.
    fn attempt(&self) -> Result<String, String> {
        let state_dir = ensure_state_dir(self.spec.state_dir.as_deref())?;
        let spec = SpawnSpec::new(&self.spec.exec)
            .current_dir(&self.spec.dir)
            .stdio(SpawnStdio::PipedDuplex);
        // Unconfined, in a tracked group, as the trigger child is: no seam carries a stack
        // here.
        let (mut child, pgid) = self
            .groups
            .spawn_in_group(&self.token, &spec, &SandboxStack::default())
            .map_err(|err| {
                format!(
                    "its executable {} could not be run: {err}",
                    self.spec.exec.display()
                )
            })?;
        let child_pid = child.id();
        let Some(mut stdin) = child.stdin.take() else {
            // Unreachable with `PipedDuplex`; such a child would never hear its shutdown.
            self.groups.kill_group_now(&self.token);
            let _ = child.wait();
            self.groups.deregister(pgid);
            return Err("its stdin could not be opened".to_owned());
        };
        // Bounded at one, as the trigger wire's is.
        let (replies, framer) = spawn_framer(child.stdout.take(), MAX_LINE);
        let stderr = child.stderr.take();

        if let Err(problem) = self.greet(&mut stdin, &replies, &state_dir) {
            drop(stdin);
            self.groups.kill_group_now(&self.token);
            let _ = child.wait();
            drop(replies);
            let _ = framer.join();
            self.groups.deregister(pgid);
            return Err(problem);
        }

        // Greeted: the set takes the write half, so a stop can drop it.
        *lock(&self.stdin) = Some(stdin);
        self.daemon.companion(
            &self.spec.name,
            "started",
            Some(&format!("pid={child_pid}")),
        );
        let out_pump = {
            let daemon = Arc::clone(&self.daemon);
            let name = self.spec.name.clone();
            thread::spawn(move || {
                while let Ok(line) = replies.recv() {
                    match line {
                        ReplyLine::Line(text) => {
                            daemon.companion(&name, "out", Some(text.trim_end_matches('\n')));
                        }
                        ReplyLine::OverCap => daemon.companion(
                            &name,
                            "out",
                            Some(&format!("(a line over {MAX_LINE} bytes was dropped)")),
                        ),
                    }
                }
            })
        };
        let err_pump = {
            let daemon = Arc::clone(&self.daemon);
            let name = self.spec.name.clone();
            thread::spawn(move || {
                if let Some(err) = stderr {
                    pump_lines(BufReader::new(err), &daemon, &name, "err");
                }
            })
        };

        let ended = match child.wait() {
            Ok(status) => match status.code() {
                Some(code) => format!("status {code}"),
                None => format!(
                    "killed by signal {}",
                    std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0)
                ),
            },
            Err(err) => format!("it could not be reaped: {err}"),
        };
        let _ = out_pump.join();
        let _ = err_pump.join();
        let _ = framer.join();
        self.groups.deregister(pgid);
        // Dropped only now, so a stop's EOF has something to close until the child exits.
        *lock(&self.stdin) = None;
        Ok(ended)
    }

    /// The `hello` call, which hands over the plugin's `state_dir`. Every failure here is a
    /// start failure; a `proto` disagreement names both versions, so the author knows which
    /// build to target.
    fn greet(
        &self,
        stdin: &mut ChildStdin,
        replies: &mpsc::Receiver<ReplyLine>,
        state_dir: &Path,
    ) -> Result<(), String> {
        let request = afkd_wire::proto::to_line(&HelloRequest {
            call: HELLO,
            proto: self.spec.proto,
            name: afkd_lang::unqualified(&self.spec.name),
            socket: &self.socket.to_string_lossy(),
            settings: &self.spec.settings,
            state_dir: &state_dir.to_string_lossy(),
        });
        // A write error is not raised: an early exit gives `EPIPE`, and the missing reply is
        // the verdict.
        let _ = stdin.write_all(request.as_bytes());
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
        let reply = match replies.recv_timeout(self.limits.call_deadline) {
            Ok(ReplyLine::Line(reply)) => reply,
            Ok(ReplyLine::OverCap) => {
                return Err(format!(
                    "it answered `hello` with a line over {MAX_LINE} bytes"
                ))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "it did not answer `hello` within {}s",
                    self.limits.call_deadline.as_secs_f64()
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("it closed its stdout without answering `hello`".to_owned())
            }
        };
        let hello: HelloReply = serde_json::from_str(&reply)
            .map_err(|err| format!("it wrote a malformed `hello` reply: {err}"))?;
        if hello.proto != self.spec.proto {
            return Err(format!(
                "it answered `hello` with plugin protocol {}; this afkd speaks {}",
                hello.proto, self.spec.proto
            ));
        }
        if !hello.ok {
            return Err("it refused the `hello` handshake".to_owned());
        }
        Ok(())
    }
}

/// Streams one of the child's pipes into the daemon log, each line capped at [`MAX_LINE`].
/// Not `drain_capturing`: the daemon log is no `LogSink`, and owns its own framing.
fn pump_lines(mut reader: impl BufRead, daemon: &DaemonLog, name: &str, verb: &str) {
    loop {
        let mut line = Vec::new();
        match std::io::Read::take(reader.by_ref(), MAX_LINE as u64).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        daemon.companion(name, verb, Some(text.trim_end_matches('\n')));
    }
}

/// The `hello` request.
#[derive(Debug, Serialize)]
struct HelloRequest<'a> {
    call: &'static str,
    proto: u32,
    name: &'a str,
    socket: &'a str,
    settings: &'a serde_json::Value,
    state_dir: &'a str,
}

/// The `hello` reply; unknown fields are ignored.
#[derive(Debug, Deserialize)]
struct HelloReply {
    proto: u32,
    ok: bool,
}

/// The seams that need no child: the restart policy's ladder and park, and
/// `reconcile`'s three-way diff over hand-built specs — and one run of the supervision
/// loop itself over real children that will not stay up.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::LogFormat;

    fn spec(name: &str, settings: serde_json::Value) -> CompanionSpec {
        CompanionSpec {
            name: name.to_owned(),
            exec: PathBuf::from("/plugins").join(name).join("bin/run"),
            dir: PathBuf::from("/plugins").join(name),
            proto: afkd_plugin_host::plugins::PROTO_V2,
            settings,
            state_dir: None,
        }
    }

    /// The restart policy, read off the policy itself. A child that will not stay up climbs
    /// a 1s doubling ladder and the fifth consecutive failure parks instead of waiting
    /// again. The ceiling holds rather than overshooting — a companion nobody notices must
    /// not drift into hour-long waits. And survival is the only thing that resets, both the
    /// count and the ladder: without it a crash-looping child that happened to restart
    /// cleanly once would never park.
    #[test]
    fn the_restart_policy_doubles_to_its_ceiling_parks_on_the_fifth_and_resets_on_survival() {
        let limits = Limits::default();
        let mut restarts = Restarts::new(&limits);
        let ladder: Vec<AfterRun> = (0..5).map(|_| restarts.after(false, &limits)).collect();
        assert_eq!(
            ladder,
            [
                AfterRun::RestartIn(Duration::from_secs(1)),
                AfterRun::RestartIn(Duration::from_secs(2)),
                AfterRun::RestartIn(Duration::from_secs(4)),
                AfterRun::RestartIn(Duration::from_secs(8)),
                AfterRun::Park(5),
            ],
            "1s doubling, and the park is at exactly {FAILURE_BOUND}"
        );

        // A 60s ceiling, the count held off the park by hand so the doubling alone is read.
        let capped = Limits {
            backoff_ceiling: Duration::from_secs(60),
            ..Limits::default()
        };
        let mut restarts = Restarts::new(&capped);
        let mut seen = Vec::new();
        for _ in 0..8 {
            if let AfterRun::RestartIn(waiting) = restarts.after(false, &capped) {
                seen.push(waiting.as_secs());
            }
            restarts.failures = 0;
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 32, 60, 60], "capped, and held there");

        // Four failures, one long run: the count is back to zero and the ladder at its base,
        // and the five that follow start over rather than parking on the next failure.
        let mut restarts = Restarts::new(&limits);
        for _ in 0..4 {
            restarts.after(false, &limits);
        }
        assert_eq!(restarts.failures, 4, "one short of the bound");
        assert_eq!(
            restarts.after(true, &limits),
            AfterRun::RestartIn(Duration::from_secs(1)),
            "a run that survived waits the base again, not the 16s the ladder had reached"
        );
        assert_eq!(restarts.failures, 0);
        let after: Vec<AfterRun> = (0..5).map(|_| restarts.after(false, &limits)).collect();
        assert_eq!(after.last(), Some(&AfterRun::Park(5)));
    }

    /// The policy above, driven through the real supervision loop: two children that will
    /// not stay up — one answers `hello` and exits (a run that ended), one exits without
    /// answering (a start that failed). Each is restarted on the doubling backoff held at its
    /// ceiling, then parked with a line naming the count and the way back, and nothing
    /// restarts it after. Millisecond limits, so the ladder is climbed in under a second.
    #[test]
    fn a_child_that_keeps_exiting_is_restarted_then_parked() {
        let home = tempfile::TempDir::new().expect("tempdir");
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));
        let limits = Limits {
            call_deadline: Duration::from_secs(5),
            backoff_base: Duration::from_millis(50),
            backoff_ceiling: Duration::from_millis(200),
            survival: Duration::from_secs(5),
            stdin_grace: Duration::from_secs(1),
        };
        let set = Companions::new(
            &home.path().join("sock"),
            &ChildProcessGroups::new(),
            &daemon,
            limits,
        );
        let children = [
            (
                "@acme/greeter",
                format!(
                    "read hello\necho '{{\"ok\":true,\"proto\":{}}}'\n",
                    afkd_plugin_host::plugins::PROTO_V2
                ),
                "exited",
            ),
            ("@acme/mute", "exit 0\n".to_owned(), "start failed"),
        ];
        for (name, body, _) in &children {
            let dir = home.path().join(name);
            std::fs::create_dir_all(&dir).expect("mk the plugin dir");
            let exec = dir.join("run");
            std::fs::write(&exec, format!("#!/bin/sh\n{body}")).expect("write the child");
            let mut perms = std::fs::metadata(&exec).expect("stat").permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&exec, perms).expect("chmod");
            set.start(CompanionSpec {
                name: name.to_string(),
                exec,
                dir,
                proto: afkd_plugin_host::plugins::PROTO_V2,
                settings: serde_json::json!({}),
                state_dir: Some(home.path().join("plugin-state").join(name)),
            });
        }
        let log_path = home.path().join(afkd_wire::paths::DAEMON_LOG_FILENAME);
        let read_log = || std::fs::read_to_string(&log_path).unwrap_or_default();
        let parked = |log: &str, name: &str| {
            log.contains(&format!(
                "companion {name}: parked (5 consecutive failures with no 5s of uptime \
                 between them; a reload re-arms it)"
            ))
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !children.iter().all(|(name, ..)| parked(&read_log(), name)) {
            assert!(Instant::now() < deadline, "never parked:\n{}", read_log());
            thread::sleep(Duration::from_millis(20));
        }
        // Several ceilings later, the park still holds.
        thread::sleep(Duration::from_millis(600));
        let log = read_log();
        set.stop_all();

        for (name, _, ended) in &children {
            // A spawn can lose a race with a parallel test's fork (`ETXTBSY`) and read as a
            // failed start, but only the first: the rest of the ladder shows how each ended.
            assert!(
                log.contains(&format!("companion {name}: {ended} (")),
                "{name}:\n{log}"
            );
            let delays: Vec<&str> = log
                .lines()
                .filter_map(|line| {
                    line.split(&format!("companion {name}: restarting (in "))
                        .nth(1)
                })
                .filter_map(|rest| rest.split(')').next())
                .collect();
            assert_eq!(
                delays,
                ["50ms", "100ms", "200ms", "200ms"],
                "{name} doubles to its ceiling, then parks:\n{log}"
            );
        }
    }

    /// The three-way diff a reload decides on. Specs compare by **value**, because
    /// `companion_specs` types a duration as its milliseconds, so `refresh 1m` respelled
    /// `refresh 60s` is no change, while a changed value restarts. Over a set that is not
    /// one element — a removal, an addition, a by-value change, a respelling and an untouched
    /// neighbour in one reload — and over the empty edges on both sides, so a companion set
    /// removed wholesale is not mistaken for "nothing changed".
    #[test]
    fn diff_compares_by_value_across_every_edge() {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let reconciled = |started: &[&str], stopped: &[&str], restarted: &[&str]| Reconciled {
            started: names(started),
            stopped: names(stopped),
            restarted: names(restarted),
        };
        let webui = spec("webui", serde_json::json!({"port": "8770"}));
        let live = vec![
            webui.clone(),
            spec(
                "notify",
                serde_json::json!({"url": "https://example.test/hook"}),
            ),
            // Lowered from `refresh 1m`.
            spec("exporter", serde_json::json!({"refresh": 60_000})),
            spec("legacy", serde_json::json!({})),
        ];
        let reloaded = vec![
            spec("webui", serde_json::json!({"port": "8771"})),
            spec(
                "notify",
                serde_json::json!({"url": "https://example.test/hook"}),
            ),
            // Lowered from `refresh 60s` — the same value, a different spelling.
            spec("exporter", serde_json::json!({"refresh": 60_000})),
            spec("metrics", serde_json::json!({})),
        ];
        for (label, held, wanted, want) in [
            (
                "a live set",
                live,
                reloaded,
                reconciled(&["metrics"], &["legacy"], &["webui"]),
            ),
            (
                "emptied",
                vec![webui.clone()],
                vec![],
                reconciled(&[], &["webui"], &[]),
            ),
            (
                "filled",
                vec![],
                vec![webui],
                reconciled(&["webui"], &[], &[]),
            ),
            ("nothing either side", vec![], vec![], Reconciled::default()),
        ] {
            let held: HashMap<String, CompanionSpec> = held
                .into_iter()
                .map(|spec| (spec.name.clone(), spec))
                .collect();
            assert_eq!(diff(&held, &wanted), want, "{label}");
        }
    }
}
