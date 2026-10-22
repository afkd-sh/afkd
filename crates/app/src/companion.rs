//! The **companion supervisor** (ADR-0082 §1/§7): the daemon runs one child per installed
//! companion, keeps it alive, tells it where the control socket is, and ends it on the way
//! down.
//!
//! Installing a companion is the opt-in (lang-v2 §16.1). That is the whole trust boundary
//! (§12): the config directory the operator installed it into, whose
//! `plugins/@scope/name.afkd` configures it, and nothing afkd places on disk outside it is
//! ever a silent code-execution channel.
//!
//! One line in, one line out, in the framing §6 already fixes — newline-delimited JSON,
//! [`MAX_LINE`] capped, unknown fields ignored, `proto` equality:
//!
//! ```text
//! → {"call":"hello","proto":2,"name":"@acme/webui",
//!    "socket":"/home/you/.local/state/afkd/sock",
//!    "settings":{"port":8770}}
//! ← {"ok":true,"proto":2}
//! ```
//!
//! Then afkd says nothing more, ever. **The child's work is on the control socket**, where
//! it attaches as any `afkd top` does (ADR-0060) — which is what keeps this shape's
//! extension point "the control socket, as a client" and costs afkd no new protocol
//! surface. The socket path crosses as *data* rather than being left for the child to
//! re-derive: a companion must never re-implement ADR-0075's precedence, and one under
//! `AFKD_HOME=/var/lib/afkd` has to reach the right daemon.
//!
//! **stdout is protocol only until the handshake; stderr never is.** After the reply both
//! streams are the debug channel and are pumped line-by-line into the daemon log under the
//! plugin's own tag, exactly as a trigger child's stderr is pumped into its service's sink
//! — a companion has no service, so [`DaemonLog`](crate::DaemonLog) is its sink.
//!
//! **Lifetime.** A child that exits is restarted on a doubling backoff, and the backoff
//! resets once it has stayed up for [`Limits::survival`]; a child that will not stay up is
//! **parked** after [`FAILURE_BOUND`] consecutive failures with one line naming it, rather
//! than restarted forever. A reload re-arms a parked companion for free, because a reload
//! restarts the companions whose settings changed — deliberately **not** ADR-0028's
//! restart-to-adopt exception, which exists to protect a running service's in-flight work:
//! a companion has none, its state is a page a browser will re-fetch.
//!
//! **Shutdown closes stdin first.** EOF on stdin is the companion's signal to close its
//! listener and its streams; after [`Limits::stdin_grace`] the tracked group is ended with
//! `kill_group_now`, and `kill_all` at process exit stays the backstop it already is. The
//! grace is **per companion, serially**: N companions cost up to N × grace on a drain,
//! which is acceptable at today's N (one companion is the realistic case) and simpler than a
//! join-all fan-out.
//!
//! **The lock is never held across a join.** [`Companions::stop_all`] takes the entries out
//! of the map under the lock and *releases it* before it touches a child: joining a
//! supervision thread while holding `live` would deadlock against a thread reaching for the
//! same lock, and this suite reports a deadlock as a timeout with no output rather than as
//! a red assertion. The ordering is written here, not only in the code.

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

use crate::plugintrigger::{spawn_framer, ReplyLine};
use crate::proto::MAX_LINE;
use crate::DaemonLog;

/// The one call this protocol makes.
const HELLO: &str = "hello";

/// How many consecutive failures — with no [`Limits::survival`] of uptime between them —
/// park a companion. A silently absent web UI is bad; a log line every minute forever is
/// worse. Not a constructor argument: the number is the policy, and no test needs it
/// smaller than the ladder it already rides.
const FAILURE_BOUND: u32 = 5;

/// The timings the supervisor runs on.
///
/// Constructor arguments rather than bare constants read at the call site, for the reason
/// [`CALL_DEADLINE`](crate::plugintrigger)'s own doc gives: the restart/park test injects
/// milliseconds instead of sleeping out a minute of wall clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// How long the `hello` reply may take before the child is given up on — the same
    /// 60 s deadline the trigger protocol gives every call (ADR-0082 §7).
    pub(crate) call_deadline: Duration,
    /// The first wait after a child exits, doubled on each further failure.
    pub(crate) backoff_base: Duration,
    /// The ceiling that doubling stops at. A web UI whose port is taken must not become a
    /// fork bomb; one killed by an OOM sweep must still come back.
    pub(crate) backoff_ceiling: Duration,
    /// How long a child must stay up for its run to count as a success, resetting the
    /// failure count and the backoff.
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
    /// The production limits, with each one overridable from the environment.
    ///
    /// **Test-only, like `AFKD_FAKE_NOW`** and like `AFKD_CONTROL_ACCEPT_MS`
    /// ([`control`](crate::control)), whose doc states this same bargain for this same
    /// reason: paying a minute of wall clock per restart leg would be worse for the suite
    /// than a read of the environment here. Not documented in `docs/cli.md` — these are
    /// not operator knobs, and a malformed value falls back to the constant rather than
    /// refusing a daemon over a variable nobody was supposed to set.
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

/// Whole milliseconds out of one [`Limits::from_env`] variable (or one of `afkd stop`'s two
/// waits), or the constant behind it.
///
/// Split out so the fallback is decidable without touching process-global environment,
/// which every test in this binary shares. A malformed value takes the **same** arm an
/// absent one does: refusing a daemon over a variable nobody was supposed to set would be
/// the worse failure.
pub(crate) fn millis_or(raw: Option<String>, fallback: Duration) -> Duration {
    raw.and_then(|raw| raw.parse::<u64>().ok())
        .map_or(fallback, Duration::from_millis)
}

/// Where one companion's restart policy stands: how many times in a row it has failed, and
/// how long the next wait is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Restarts {
    failures: u32,
    backoff: Duration,
}

/// What the supervisor does once a run of the child has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterRun {
    /// Wait this long, then spawn again.
    RestartIn(Duration),
    /// Stop restarting, having failed this many times in a row.
    Park(u32),
}

impl Restarts {
    /// The state a freshly started companion is in.
    fn new(limits: &Limits) -> Self {
        Self {
            failures: 0,
            backoff: limits.backoff_base,
        }
    }

    /// Fold one ended run into the policy and say what happens next.
    ///
    /// `survived` is "the child stayed up at least [`Limits::survival`]", which is the one
    /// thing that resets both counters — a restart on its own resets nothing, or a child
    /// crash-looping every 200 ms would never park.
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

/// One configured companion, resolved once per start or reload from the carried registry
/// by [`companion_specs`](crate::factories::companion_specs).
///
/// [`PartialEq`] is the reload's whole diff: two specs compare equal exactly when nothing
/// about the child would change, and `settings` is compared **by value** (a duration is
/// typed, its milliseconds), so `refresh 1m` against `refresh 60s` is not a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompanionSpec {
    /// The companion's install name, `@scope/name`.
    pub(crate) name: String,
    /// The program to spawn — the manifest's `exec`, already joined onto the plugin's own
    /// directory by discovery.
    pub(crate) exec: PathBuf,
    /// The plugin's own directory, which is the child's working directory.
    pub(crate) dir: PathBuf,
    /// The plugin protocol its manifest declares, which `hello` speaks.
    pub(crate) proto: u32,
    /// Its `plugins/@scope/name.afkd`, typed by its manifest, defaults filled.
    pub(crate) settings: serde_json::Value,
}

/// What one [`Companions::reconcile`] did, for the reload's per-companion detail lines.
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
    /// The one spawn chokepoint (ADR-0011 §7).
    groups: Arc<ChildProcessGroups>,
    /// A companion has no service, so the daemon log is its sink.
    daemon: Arc<DaemonLog>,
    limits: Limits,
    /// The live set, keyed by plugin name. **Never** locked across a join — see the module
    /// doc.
    live: Mutex<HashMap<String, Live>>,
}

/// One live companion's handles, held by the set and never by its own thread.
struct Live {
    /// What it was started from — the reload compares against this.
    spec: CompanionSpec,
    /// The tracked process group's token, `plugin:<name>`, so the forced-shutdown reap
    /// finds the child.
    token: String,
    /// Flipped to tell the supervision thread to stop restarting.
    stop: StopToken,
    /// Flipped by the supervision thread on its way out, so a stop can wait for the child
    /// to go without blocking on a `join` it cannot time out.
    done: StopToken,
    /// The child's write half. Dropping it is the companion's shutdown signal.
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

    /// Start one companion: spawn its supervision thread and record its handles.
    ///
    /// A name already live is left alone — the reload reaches every transition through
    /// [`Self::reconcile`], and starting a second child under one name would leave the
    /// first untracked.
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

    /// Stop every companion, in one pass.
    ///
    /// The entries come **out of the map under the lock**, and the lock is released before
    /// any child is touched; see the module doc for why that ordering is load-bearing.
    pub(crate) fn stop_all(&self) {
        let entries: Vec<Live> = std::mem::take(&mut *lock(&self.live))
            .into_values()
            .collect();
        for entry in entries {
            self.end(entry);
        }
    }

    /// Stop the one companion `name`, if it is live.
    fn stop_one(&self, name: &str) {
        let entry = lock(&self.live).remove(name);
        if let Some(entry) = entry {
            self.end(entry);
        }
    }

    /// Bring the live set in line with `specs`: start what is new, stop what left, and
    /// restart what changed by value — and only that.
    ///
    /// A restart re-arms a **parked** companion for free: its supervision thread has
    /// already returned, so the stop half joins a finished thread and the start half spawns
    /// a fresh one.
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

    /// End one companion: close its stdin, give it the grace, then end its group and join.
    ///
    /// `kill_group_now` runs unconditionally — it is a no-op on a group that has already
    /// gone — and it is what unblocks the supervision thread's `wait`, so the `join` below
    /// it can never be the thing that hangs.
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
        // A companion whose supervision thread has already returned — one this run parked —
        // has no child to signal and never sees an EOF. Read that *before* the wait, so the
        // line says what happened instead of reporting the latch as a clean goodbye.
        let already_gone = done.is_stopped();
        // The shutdown signal: EOF on stdin, so a cooperative companion closes its listener
        // and its streams before anything is signalled at it.
        drop(lock(&stdin).take());
        let how = match (already_gone, done.wait_timeout(self.limits.stdin_grace)) {
            (true, _) => "was not running".to_string(),
            (false, WaitOutcome::Interrupted) => "eof".to_string(),
            (false, WaitOutcome::Elapsed) => {
                format!("killed after {:?}", self.limits.stdin_grace)
            }
        };
        self.groups.kill_group_now(&token);
        let _ = thread.join();
        self.daemon.companion(&spec.name, "stopped", Some(&how));
    }
}

/// The panic-unwind backstop: no companion outlives the daemon even when the run path
/// never reached its `stop_all`. `kill_all` at forced shutdown stays the process-exit
/// backstop it already is.
impl Drop for Companions {
    fn drop(&mut self) {
        for entry in lock(&self.live).values() {
            entry.stop.stop();
            self.groups.kill_group_now(&entry.token);
        }
    }
}

/// The three-way diff one [`Companions::reconcile`] applies — decided over values alone, so
/// the rule is pinned without a child: a name only the config has starts, a name only the
/// live set has stops, and a name in both restarts **iff** its spec differs by value.
///
/// Both lists are sorted, so the reload narrates a stable order rather than a hash one.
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

/// Everything one supervision thread owns. Deliberately **not** a handle on
/// [`Companions`]: the thread never touches the live map, which is what makes a stop's
/// take-then-join ordering sufficient rather than merely conventional.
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
    /// Spawn, greet, pump and restart until the set stops this companion or the failures
    /// bound parks it.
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

    /// One run of the child: spawn it, greet it, pump both its streams into the daemon log,
    /// and wait for it to end. `Ok` is how it ended; `Err` is a **start** failure, and the
    /// group has already been ended by the time it is returned.
    fn attempt(&self) -> Result<String, String> {
        let spec = SpawnSpec::new(&self.spec.exec)
            .current_dir(&self.spec.dir)
            .stdio(SpawnStdio::PipedDuplex);
        // Unconfined, in a tracked group under `plugin:<name>` — the posture ADR-0082 §7
        // fixes for the trigger child, for the same reason (no seam carries a confinement
        // stack here) and recorded the same way.
        let (mut child, pgid) = self
            .groups
            .spawn_in_group(&self.token, &spec, &SandboxStack::default())
            .map_err(|err| {
                format!(
                    "its executable {} could not be run: {err}",
                    self.spec.exec.display()
                )
            })?;
        let pid = child.id();
        let Some(mut stdin) = child.stdin.take() else {
            // Unreachable with `PipedDuplex`, but a child nothing can ever talk to is one
            // that would never hear its own shutdown either.
            self.groups.kill_group_now(&self.token);
            let _ = child.wait();
            self.groups.deregister(pgid);
            return Err("its stdin could not be opened".to_string());
        };
        // Bounded at one, exactly as the trigger wire's is. Between the handshake and the
        // drain thread below, that park is the only backpressure there is, and it lasts
        // microseconds.
        let (replies, framer) = spawn_framer(child.stdout.take());
        let stderr = child.stderr.take();

        if let Err(problem) = self.greet(&mut stdin, &replies) {
            drop(stdin);
            self.groups.kill_group_now(&self.token);
            let _ = child.wait();
            drop(replies);
            let _ = framer.join();
            self.groups.deregister(pgid);
            return Err(problem);
        }

        // Greeted: the write half becomes the set's, so a stop can drop it, and both
        // streams become the debug channel.
        *lock(&self.stdin) = Some(stdin);
        self.daemon
            .companion(&self.spec.name, "started", Some(&format!("pid={pid}")));
        let out_pump = {
            let daemon = Arc::clone(&self.daemon);
            let name = self.spec.name.clone();
            thread::spawn(move || {
                while let Ok(line) = replies.recv() {
                    match line {
                        ReplyLine::Line(text) => {
                            daemon.companion(&name, "out", Some(text.trim_end_matches('\n')))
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
        // The child is gone, so both pipes are at EOF and both pumps end on their own.
        let _ = out_pump.join();
        let _ = err_pump.join();
        let _ = framer.join();
        self.groups.deregister(pgid);
        // Dropped only now: holding the write half open past the child's exit would leave a
        // stop's EOF with nothing to close.
        *lock(&self.stdin) = None;
        Ok(ended)
    }

    /// The `hello` call: the protocol version, the plugin's own name, the socket the daemon
    /// bound, and its settings.
    ///
    /// Every failure here is a **start** failure. A `proto` disagreement names **both**
    /// versions, because "this afkd speaks 2" is the half of the sentence that tells the
    /// author which build to target.
    fn greet(
        &self,
        stdin: &mut ChildStdin,
        replies: &mpsc::Receiver<ReplyLine>,
    ) -> Result<(), String> {
        let request = crate::proto::to_line(&HelloRequest {
            call: HELLO,
            proto: self.spec.proto,
            name: &self.spec.name,
            socket: &self.socket.to_string_lossy(),
            settings: &self.spec.settings,
        });
        // A write error is deliberately not raised: a child that exited before reading gives
        // us `EPIPE` here, and the reply's absence is the verdict that names what happened.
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
                return Err("it closed its stdout without answering `hello`".to_string())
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
            return Err("it refused the `hello` handshake".to_string());
        }
        Ok(())
    }
}

/// Stream one of the child's pipes into the daemon log, one line per event, each bounded at
/// [`MAX_LINE`] so a child writing without newlines cannot grow a buffer.
///
/// Deliberately not [`drain_capturing`](afkd_system::drain_capturing): that writes **bytes** to a
/// `dyn LogSink`, and the daemon log is not one — adapting it would reformat bytes back into
/// a string to hand to a verb that already takes `&str`, and would step around the
/// `--log-format` framing `DaemonLog` owns.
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

/// The `hello` request. `socket` crosses as data so a companion never re-derives it.
#[derive(Debug, Serialize)]
struct HelloRequest<'a> {
    call: &'static str,
    proto: u32,
    name: &'a str,
    socket: &'a str,
    settings: &'a serde_json::Value,
}

/// The `hello` reply. Unknown fields are ignored (§6's tolerance rule).
#[derive(Debug, Deserialize)]
struct HelloReply {
    proto: u32,
    ok: bool,
}

#[cfg(test)]
mod tests {
    //! The seams that need no child: the restart policy's ladder and park, the env seam's
    //! fallback, and `reconcile`'s three-way diff over hand-built specs — and one run of the
    //! supervision loop itself over real children that will not stay up.

    use super::*;
    use crate::LogFormat;

    fn spec(name: &str, settings: serde_json::Value) -> CompanionSpec {
        CompanionSpec {
            name: name.to_string(),
            exec: PathBuf::from("/plugins").join(name).join("bin/run"),
            dir: PathBuf::from("/plugins").join(name),
            proto: crate::plugins::PROTO_V2,
            settings,
        }
    }

    /// A child that will not stay up: the ladder doubles, and the fifth consecutive failure
    /// parks instead of waiting again.
    #[test]
    fn a_child_that_never_survives_climbs_the_ladder_then_parks() {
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
                    crate::plugins::PROTO_V2
                ),
                "exited",
            ),
            ("@acme/mute", "exit 0\n".to_string(), "start failed"),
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
                proto: crate::plugins::PROTO_V2,
                settings: serde_json::json!({}),
            });
        }
        let log_path = home.path().join(crate::paths::DAEMON_LOG_FILENAME);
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

    /// The ceiling holds rather than overshooting it — a companion nobody notices must not
    /// drift into hour-long waits. Driven with a survival long enough never to be reached,
    /// so only the doubling is under test.
    #[test]
    fn the_backoff_stops_doubling_at_its_ceiling() {
        let limits = Limits {
            backoff_ceiling: Duration::from_secs(60),
            ..Limits::default()
        };
        // A survival between each failure keeps the count off the park, leaving the ladder
        // free to run long — but a survival also resets the backoff, so the ladder is read
        // from a fresh state and stepped by hand.
        let mut restarts = Restarts::new(&limits);
        let mut seen = Vec::new();
        for _ in 0..8 {
            if let AfterRun::RestartIn(waiting) = restarts.after(false, &limits) {
                seen.push(waiting.as_secs());
            }
            // Keep the park out of the way: the doubling, not the bound, is the subject.
            restarts.failures = 0;
        }
        assert_eq!(
            seen.as_slice(),
            &[1, 2, 4, 8, 16, 32, 60, 60],
            "doubling is capped at the ceiling, and holds there"
        );
    }

    /// Survival is the only thing that resets: four failures, one long run, and the count is
    /// back to zero with the ladder at its base. Without this a crash-looping child that
    /// happened to restart cleanly once would never park.
    #[test]
    fn a_survival_resets_both_the_count_and_the_ladder() {
        let limits = Limits::default();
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
        // …and the five that follow start over rather than parking on the next failure.
        let after = (0..5)
            .map(|_| restarts.after(false, &limits))
            .collect::<Vec<_>>();
        assert_eq!(after.last(), Some(&AfterRun::Park(5)));
    }

    /// The env seam falls back to the constant on an absent **and** on a malformed value.
    #[test]
    fn a_malformed_limit_variable_falls_back_to_its_constant() {
        let minute = Duration::from_secs(60);
        assert_eq!(millis_or(None, minute), minute);
        assert_eq!(millis_or(Some("soon".into()), minute), minute);
        assert_eq!(millis_or(Some("-1".into()), minute), minute);
        assert_eq!(millis_or(Some("".into()), minute), minute);
        assert_eq!(
            millis_or(Some("50".into()), minute),
            Duration::from_millis(50),
            "a well-formed override is taken"
        );
    }

    /// The by-value rule, at the level [`diff`] decides on: two specs whose settings differ
    /// only in a duration's spelling are **equal**, because `companion_specs` types a
    /// duration as its milliseconds. A different value is not.
    #[test]
    fn specs_compare_by_value_not_by_spelling() {
        // What `companion_specs` types `refresh 1m` and `refresh 60s` as alike.
        let canonical = serde_json::json!({"refresh": 60_000, "port": 8770});
        assert_eq!(
            spec("webui", canonical.clone()),
            spec("webui", canonical.clone()),
            "the same lowered tree is the same companion"
        );
        assert_ne!(
            spec("webui", canonical),
            spec(
                "webui",
                serde_json::json!({"refresh": 60_000, "port": 8771})
            ),
            "a changed value is a changed companion"
        );
    }

    /// The three-way diff over a set that is not one element: a removal, an addition, a
    /// by-value change, a respelling that is not one, and an untouched neighbour — all in
    /// one reload.
    #[test]
    fn reconcile_diffs_a_live_set_three_ways() {
        let held: HashMap<String, CompanionSpec> = [
            spec("webui", serde_json::json!({"port": "8770"})),
            spec(
                "notify",
                serde_json::json!({"url": "https://example.test/hook"}),
            ),
            // Lowered from `refresh 1m`.
            spec("exporter", serde_json::json!({"refresh": "60000ms"})),
            spec("legacy", serde_json::json!({})),
        ]
        .into_iter()
        .map(|spec| (spec.name.clone(), spec))
        .collect();
        let wanted = vec![
            spec("webui", serde_json::json!({"port": "8771"})),
            spec(
                "notify",
                serde_json::json!({"url": "https://example.test/hook"}),
            ),
            // Lowered from `refresh 60s` — the same value, a different spelling.
            spec("exporter", serde_json::json!({"refresh": "60000ms"})),
            spec("metrics", serde_json::json!({})),
        ];

        let out = diff(&held, &wanted);
        assert_eq!(out.started, ["metrics"], "only the new install starts");
        assert_eq!(out.stopped, ["legacy"], "only the removed install stops");
        assert_eq!(
            out.restarted,
            ["webui"],
            "only the by-value change restarts — not the respelling, not the untouched one"
        );
    }

    /// An empty config against a live set is every companion stopping, and an empty live set
    /// against a config is every one starting: the two edges the reload has to get right so
    /// a companion set removed wholesale is not mistaken for "nothing changed".
    #[test]
    fn diff_handles_the_empty_edges_on_both_sides() {
        let one = spec("webui", serde_json::json!({"port": "8770"}));
        let held: HashMap<String, CompanionSpec> =
            [(one.name.clone(), one.clone())].into_iter().collect();

        let emptied = diff(&held, &[]);
        assert_eq!(emptied.stopped, ["webui"]);
        assert!(emptied.started.is_empty() && emptied.restarted.is_empty());

        let filled = diff(&HashMap::new(), std::slice::from_ref(&one));
        assert_eq!(filled.started, ["webui"]);
        assert!(filled.stopped.is_empty() && filled.restarted.is_empty());

        assert_eq!(
            diff(&HashMap::new(), &[]),
            Reconciled::default(),
            "no companions either side is no work at all"
        );
    }
}
