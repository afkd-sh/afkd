//! The child process-group adapter [`ChildProcessGroups`] behind
//! [`ProcessGroups`] (ADR-0005 decision 7).
//!
//! One [`ChildProcessGroups`] is shared (`Arc`) by every effectful adapter that
//! spawns a child. Each child is put in its **own** process group (`setpgid`, via
//! [`std::os::unix::process::CommandExt::process_group`]) and registered as
//! `(run token, pgid)`; it is deregistered when reaped. It is the
//! single mechanism behind both the per-agent deadline cut-short
//! ([`ProcessGroups::kill_group`]) and the forced-shutdown kill-everything
//! ([`ProcessGroups::kill_all`]), so no child is left orphaned.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use afkd_engine::context::RunToken;
use afkd_engine::process::ProcessGroups;
use afkd_engine::sandbox::{LaunchPlan, SandboxStack, SpawnDirs};
use afkd_engine::sync::lock;
use afkd_sandbox::{compose, Confiner};
use nix::errno::Errno;
use nix::sys::signal::{killpg, Signal};
pub use nix::unistd::Pid;

/// Bound + backoff for the `ETXTBSY` exec retry at the spawn chokepoint. `execve`
/// returns `ETXTBSY` ("text file busy") whenever *some* process holds a writable
/// fd to the target executable, and a concurrent `fork()` transiently inherits any
/// write fd we (or another thread) hold to a just-written binary until the forked
/// child reaches its own `exec` — the classic write-then-exec TOCTOU. A brief
/// bounded retry absorbs that window; the ~500 ms ceiling matches what cargo,
/// rustup, and uv use for this same kernel race.
const SPAWN_ETXTBSY_RETRIES: u32 = 50;
const SPAWN_ETXTBSY_BACKOFF: Duration = Duration::from_millis(10);

/// How a [`SpawnSpec`]'s child wires its standard streams. The chokepoint is the
/// **one place a `Command` is born** (ADR-0008 §7, mechanism (b)): callers hand
/// it the program+args+cwd+env+this intent, and it builds + configures the
/// `Command`, so a confinement launcher prefix can never strand a caller's
/// stdio. Each variant names its real call sites' stdio so the chokepoint
/// reproduces it precisely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnStdio {
    /// Default (inherited) stdio: the child shares the parent's stdin/stdout/
    /// stderr — the detached `run_cmd` path (ADR-0040), whose background child
    /// nobody drains, so its output flows straight to the console.
    Inherit,
    /// Null stdin, piped stdout **and** stderr: the caller drains both pipes off
    /// the returned [`Child`] — the worker launch (capturing the JSON envelope +
    /// diagnostic stderr), the worktree `git` path (capturing git's stderr), and
    /// the readiness probe (capturing the probed program's version output).
    /// Stdin is `/dev/null` so an unattended child never blocks reading input.
    PipedCapture,
    /// Piped stdout **and** stderr with stdin left **inherited** — the `run_cmd`
    /// shell path's streaming-prefix wiring (see
    /// [`crate::command::ShellCommandRunner`]). The caller streams each pipe
    /// line-by-line through [`crate::prefix::pump_to_sink`] into the run's
    /// [`LogSink`](afkd_engine::log::LogSink), stamping a `[service]` label on
    /// every line. Unlike [`SpawnStdio::PipedCapture`] the stream is consumed
    /// incrementally (not
    /// buffered to exit) and stdin is untouched, so the only change versus
    /// [`SpawnStdio::Inherit`] is how stdout/stderr are presented.
    PipedStreaming,
    /// All three streams piped: like [`SpawnStdio::PipedCapture`] but with stdin a
    /// **pipe the caller writes** rather than `/dev/null` — the worker launch when
    /// the run carries an inbox, where the provider feeds its CLI further messages
    /// mid-run and the child's exit is driven by that pipe closing rather than by
    /// its own completion. A caller that takes this variant MUST close the stdin
    /// handle: the child waits on EOF, so a dropped-but-unclosed pipe would hang it
    /// past the run.
    PipedDuplex,
}

/// A spawn request handed to the chokepoint: everything needed to **build** the
/// `Command` there (mechanism (b), ADR-0008 §7), so confinement can prepend a
/// launcher to the program+args without a caller's stdio/env/cwd ever being lost
/// in reconstruction. The chokepoint applies a [`LaunchPlan`] by exec'ing the
/// plan's launcher with `program ++ args` as its trailing arguments.
pub struct SpawnSpec {
    /// The program to exec (before any confinement launcher is prepended).
    program: OsString,
    /// The program's arguments.
    args: Vec<OsString>,
    /// The child's working directory, or `None` to inherit the parent's. Also the
    /// primary **structural** dir a confining backend binds read-write (ADR-0008
    /// §4): the worktree a step runs in is writable by construction, not by being
    /// named in the policy.
    cwd: Option<PathBuf>,
    /// Extra **structural** directories granted to the spawn beyond `cwd` (e.g.
    /// the run's scratch dir), carried so the chokepoint can hand them to the
    /// confiner as [`SpawnDirs`] and a backend binds them read-write automatically
    /// (ADR-0008 §4). Empty by default — the no-policy path never reads them.
    granted_dirs: Vec<PathBuf>,
    /// **Read-only carve-outs** inside the read-write structural grant (ADR-0015
    /// §6): subpaths of a `granted_dir` to force read-only — a read-only island in a
    /// read-write region (e.g. a worktree backing store's escape-vector carve-outs).
    /// Carried to the chokepoint as part of [`SpawnDirs`]; empty by default.
    read_only_carveouts: Vec<PathBuf>,
    /// Environment variables to add to the child's environment (each `(key,
    /// value)` is set on top of the inherited environment).
    env: BTreeMap<String, String>,
    /// The **run context** (`scratch_dir`/`name` → value) the sandbox composer late-binds
    /// a deferred `@{run:KEY}` policy path against (ADR-0011 §4.3). Distinct from `env`:
    /// it is built from the run's `RunContext` (`run_context_map`), not the child
    /// environment, so a user's `env { AFKD_SCRATCH_DIR "…" }` cannot move the sandbox
    /// boundary. Empty by default — the no-policy path never reads it.
    context: BTreeMap<String, String>,
    /// How the child wires its standard streams.
    stdio: SpawnStdio,
}

impl SpawnSpec {
    /// A spec to run `program` with `args`, inheriting the parent's environment
    /// and (by default) its stdio and working directory. Builders below refine
    /// cwd/env/stdio per call site.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            granted_dirs: Vec::new(),
            read_only_carveouts: Vec::new(),
            env: BTreeMap::new(),
            context: BTreeMap::new(),
            stdio: SpawnStdio::Inherit,
        }
    }

    /// Append one argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Append several arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Run in `dir` (the call site's working directory).
    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Add the **structural** granted directories (ADR-0008 §4) a confining
    /// backend binds read-write alongside the working dir — the engine-tracked
    /// `granted_dirs` (e.g. the scratch dir). Purely structural context for the
    /// confiner; the no-policy spawn path is unaffected.
    pub fn granted_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.granted_dirs = dirs;
        self
    }

    /// Add the **read-only carve-outs** (ADR-0015 §6) inside the read-write
    /// structural grant — subpaths of a granted dir a confining backend forces
    /// read-only even though their parent is read-write. Carried as structural
    /// context for the confiner; the no-policy spawn path is unaffected.
    pub fn read_only_carveouts(mut self, carveouts: Vec<PathBuf>) -> Self {
        self.read_only_carveouts = carveouts;
        self
    }

    /// Add the given environment variables to the child.
    pub fn envs<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env
            .extend(vars.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// Set the child's stdio intent (default [`SpawnStdio::Inherit`]).
    pub fn stdio(mut self, stdio: SpawnStdio) -> Self {
        self.stdio = stdio;
        self
    }

    /// Set the **run context** (`scratch_dir`/`name` → value) the sandbox composer
    /// late-binds a deferred `@{run:KEY}` policy path against (ADR-0011 §4.3). Handed the
    /// run's `run_context_map`, so a named scratch dir resolves to this run's path
    /// independently of any `env` override. Empty by default — no deferral.
    pub fn sandbox_context(mut self, context: BTreeMap<String, String>) -> Self {
        self.context = context;
        self
    }

    /// The spec's **structural** spawn dirs (ADR-0008 §4): the working dir and the
    /// granted dirs a confining backend binds read-write regardless of the policy.
    /// Built from `cwd`/`granted_dirs` so the chokepoint can hand them to the
    /// [`Confiner`] alongside the (declared) policy — the policy declares only what
    /// isn't derivable from these structural facts.
    ///
    /// Each path is made absolute against this process's current directory. A service
    /// that sets no `work_dir` runs in afkd's own working directory, carried as `.`, and
    /// a worktree copy under it as `./.afkd/…`; a confining backend binds each path
    /// inside a fresh root, where a relative one names that root and not the directory
    /// the spawn runs in (`bwrap --bind . .` mounts the host cwd over the sandbox's `/`).
    /// Fails when the current directory cannot be read, so the spawn fails closed
    /// (ADR-0011 §5) rather than binding a relative path.
    fn spawn_dirs(&self) -> std::io::Result<SpawnDirs> {
        let absolute = |dirs: &[PathBuf]| -> std::io::Result<Vec<PathBuf>> {
            dirs.iter().map(std::path::absolute).collect()
        };
        let working_dir = self.cwd.as_ref().map(std::path::absolute).transpose()?;
        Ok(SpawnDirs::new(working_dir, absolute(&self.granted_dirs)?)
            .with_carveouts(absolute(&self.read_only_carveouts)?)
            // The run context so the composer late-binds a deferred `@{run:KEY}` sandbox
            // path (e.g. `read_write "@{run:scratch_dir}"`) to this run's actual value at
            // spawn (ADR-0011 §4.3), not to a frozen load-time literal. Built from the
            // `RunContext`, not the child `env`, so an override cannot move the boundary.
            .with_context(self.context.clone()))
    }

    /// Build the real `Command` for this spec, applying `plan`'s launcher prefix:
    /// the spawned program becomes `plan.launcher ++ [program] ++ args` and the
    /// plan's env additions are folded into the child's environment. An identity
    /// plan ([`LaunchPlan::is_identity`]) prepends nothing, so the default /
    /// no-policy path builds exactly the `Command` the call site described — no
    /// behavior change.
    ///
    /// This is the **one place a `Command` is born** (ADR-0008 §7): stdio, cwd,
    /// and env are applied here from the spec, so a launcher prefix can never
    /// strand them.
    fn build(&self, plan: &LaunchPlan) -> Command {
        // An empty launcher (the identity plan) prepends nothing; a non-empty one
        // execs its first element, folding its remaining args + the original
        // program+args after it (e.g. `<launcher> … -- program args…`).
        let mut command = match plan.launcher.split_first() {
            None => {
                let mut c = Command::new(&self.program);
                c.args(&self.args);
                c
            }
            Some((launcher_program, launcher_args)) => {
                let mut c = Command::new(launcher_program);
                c.args(launcher_args);
                c.arg(&self.program).args(&self.args);
                c
            }
        };

        if let Some(dir) = &self.cwd {
            command.current_dir(dir);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        // The launcher's own env configuration (kept minimal in v1, often empty).
        for (key, value) in &plan.env {
            command.env(key, value);
        }
        match self.stdio {
            SpawnStdio::Inherit => {}
            SpawnStdio::PipedCapture => {
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
            }
            SpawnStdio::PipedStreaming => {
                // stdin left inherited (untouched): the only change from
                // `Inherit` is rewiring stdout/stderr so the caller can stream +
                // prefix each line.
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
            SpawnStdio::PipedDuplex => {
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
            }
        }
        command
    }
}

/// The escalation sequence sent to a group whose deadline fired: interrupt,
/// interrupt again, terminate, then forcibly kill — pausing the per-gap
/// [`GRACES`] grace after each (but the last), and stopping as soon as the group
/// is gone.
const ESCALATION: [Signal; 4] = [
    Signal::SIGINT,
    Signal::SIGINT,
    Signal::SIGTERM,
    Signal::SIGKILL,
];

/// The per-gap grace waited after each escalation signal before the next — one
/// shorter than [`ESCALATION`] because nothing escalates past the final SIGKILL
/// (a 4-signal ladder has 3 inter-signal gaps). A **generous 5 s after the first
/// (polite) SIGINT** lets a well-behaved process flush/save and leave cleanly,
/// then a **brisk 1 s** after the second SIGINT and after SIGTERM. Worst case is
/// `5 + 1 + 1 = 7 s` from deadline to a dead tree (ADR-0037).
const GRACES: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(1),
    Duration::from_secs(1),
];

/// The ladder a timed-out v2 `sh(...)` call's group gets (lang-v2 §14.1): SIGTERM,
/// then SIGKILL once the grace has passed, stopping as soon as the group is gone.
const TERMINATE: [Signal; 2] = [Signal::SIGTERM, Signal::SIGKILL];

/// How often the grace period polls for the group having gone, so escalation
/// stops promptly rather than always idling out the full second.
const POLL: Duration = Duration::from_millis(50);

/// One tracked process group: the run that spawned it and its group id.
struct Group {
    token: String,
    pgid: Pid,
}

/// The child process-group adapter: a shared record of every live child group,
/// plus the platform-selected confinement backend applied at the spawn chokepoint
/// (ADR-0011 §6/§7).
pub struct ChildProcessGroups {
    groups: Mutex<Vec<Group>>,
    /// The groups launched **detached** (ADR-0040), each under the service whose body
    /// launched it — what [`ProcessGroups::keeps_detached_alive`] answers from. A
    /// detached child is never reaped by afkd, so an entry stays until a probe finds its
    /// group gone and prunes it.
    detached: Mutex<Vec<(String, Pid)>>,
    /// The platform-selected confinement backend consulted at the chokepoint
    /// ([`ChildProcessGroups::spawn_in_group`]). Per spawn the chokepoint
    /// **composes** the run's [`SandboxStack`] into a `ResolvedPolicy`
    /// (`afkd_sandbox::compose`) and, when the result is `Some`, hands it to this
    /// confiner for a [`LaunchPlan`]. `None` means **no backend installed**: an
    /// unsandboxed spawn (empty stack / `compose → None`) still runs unchanged, but
    /// a spawn whose stack composes to a real policy **fails closed** (ADR-0011 §5)
    /// rather than run unconfined. The wiring (`afkd-app`) installs a backend on
    /// platforms that have one.
    confiner: Option<Box<dyn Confiner>>,
}

impl Default for ChildProcessGroups {
    fn default() -> Self {
        Self {
            groups: Mutex::new(Vec::new()),
            detached: Mutex::new(Vec::new()),
            confiner: None,
        }
    }
}

impl ChildProcessGroups {
    /// A fresh adapter with **no** confiner installed, shared as an `Arc` by every
    /// adapter and the supervisor. An unsandboxed spawn (empty stack) runs
    /// unchanged; a spawn whose stack composes to a real policy fails closed
    /// (ADR-0011 §5) until the wiring installs a backend.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// An adapter whose chokepoint applies `confiner` to every spawn whose stack
    /// composes to a real policy (ADR-0011 §6/§7). The platform-selected backend is
    /// installed here by the wiring layer (`afkd-app`); the default
    /// [`ChildProcessGroups::new`] installs none.
    pub fn with_confiner(confiner: Box<dyn Confiner>) -> Arc<Self> {
        Arc::new(Self {
            confiner: Some(confiner),
            ..Self::default()
        })
    }

    /// Whether a confinement backend is installed at this chokepoint (ADR-0028).
    /// **Presence only** — it exposes no vendor type, so the chokepoint stays
    /// vendor-blind. The cold-reload build path reconciles a reloaded run's confinement
    /// *need* against this presence: a reload that newly requires confinement the
    /// running chokepoint lacks is refused at reload time, because the confiner is baked
    /// in at construction ([`new`](Self::new)/[`with_confiner`](Self::with_confiner)) and
    /// cannot be hot-swapped onto a live supervisor (ADR-0011 §6/§7).
    pub fn has_confiner(&self) -> bool {
        self.confiner.is_some()
    }

    /// Record a freshly spawned child group under `token`.
    pub fn register(&self, token: &str, pgid: Pid) {
        lock(&self.groups).push(Group {
            token: token.to_string(),
            pgid,
        });
    }

    /// Record that `service` launched the group `pgid` detached (ADR-0040): a process it
    /// keeps alive outside afkd, such as a bot, which a graceful quit stops last.
    pub fn mark_detached(&self, service: &str, pgid: Pid) {
        lock(&self.detached).push((service.to_string(), pgid));
    }

    /// Forget a group once its child has been reaped.
    pub fn deregister(&self, pgid: Pid) {
        lock(&self.groups).retain(|g| g.pgid != pgid);
    }

    /// How many child groups are tracked right now — a read-only census.
    ///
    /// The one observable that makes "this adapter leaks no group" assertable from
    /// outside this crate: a per-invocation child (a `run_plugin` dispatch) must leave
    /// the record exactly as it found it, on the clean path and every failing one, or the
    /// daemon accumulates a row per run for its whole life. Exposes no pgid and no
    /// token, so it is a count and not a handle.
    pub fn tracked_groups(&self) -> usize {
        lock(&self.groups).len()
    }

    /// **The single process-spawn chokepoint** (ADR-0011 §7): build the child
    /// `Command` from `spec`, confine it under the composed `sandbox` stack, put it
    /// in its own process group, spawn it, register the child under `token`, and
    /// hand the live child back for the caller to drive (wait, capture output, or
    /// race a deadline against).
    ///
    /// # The one place a child (and its `Command`) is born
    ///
    /// Every tracked child in afkd is born here and nowhere else: the `run_cmd`
    /// shell path calls this method **directly** (then drives its own wait +
    /// per-line streaming/prefixing drain + [`ChildProcessGroups::deregister`] — see
    /// [`crate::command::ShellCommandRunner`]), the worktree `git` path goes through
    /// [`ChildProcessGroups::output_tracked`] (capturing git's stderr), and a worker
    /// provider's own launch funnels through this one call too — each by handing it a
    /// [`SpawnSpec`]. The `Command` itself
    /// is **constructed here** from the spec (mechanism (b)): the
    /// build-`Command` + confine + `process_group(0)` + spawn + record sequence
    /// has exactly one home, so "child in its own group, recorded as
    /// `(token, pgid)`" is impossible to violate by accident, a new spawn site
    /// cannot quietly appear that skips group tracking, and — crucially — a
    /// confinement launcher prefix can never strand a caller's stdio because the
    /// caller never owns the `Command`; the spec carries the stdio intent
    /// ([`SpawnStdio`]) and the chokepoint applies it after the launcher.
    ///
    /// Callers own reaping (and therefore the matching [`ChildProcessGroups::deregister`]
    /// once the child is gone); the spec carries the program/args/cwd/env/stdio,
    /// so this primitive owns the `Command`, the group placement, and the
    /// bookkeeping — nothing about how the child is driven.
    ///
    /// # Spawn→register atomicity
    ///
    /// The spawn and the record happen under **one** hold of the same lock
    /// [`ProcessGroups::kill_all`]/[`ProcessGroups::kill_group`] take, so a
    /// forced shutdown can never interleave *between* spawning a child and
    /// recording it and thereby miss it: a concurrent `kill_all` either runs
    /// fully before the child is spawned, or blocks until it is recorded and
    /// then kills it. This closes the spawn→register window cleanly rather than
    /// leaving an orphan-on-forced-quit hole.
    ///
    /// The lock is dropped only across an `ETXTBSY` backoff (see
    /// [`SPAWN_ETXTBSY_RETRIES`]), and only when **no** child is in flight — the
    /// failed `execve` produced nothing to kill — so the successful spawn and its
    /// record still happen under one hold and the guarantee is intact.
    ///
    /// # The confinement application point (ADR-0011 §6/§7)
    ///
    /// Because this is the sole chokepoint, it is the one place confinement is
    /// applied. The chokepoint **composes** the run's [`SandboxStack`] with the
    /// spec's structural [`SpawnDirs`] (`afkd_sandbox::compose`) into the
    /// effective `ResolvedPolicy`, then routes (the §7 pattern):
    ///
    /// - `compose → None` (an **empty stack** ⇒ unsandboxed) → an identity plan;
    ///   the `Command` is **exactly** what the spec described — byte-for-byte the
    ///   current unconfined behavior, no regression.
    /// - `compose → Some(rp)` with a backend installed → the backend's
    ///   [`Confiner::confine`] turns `rp` into a [`LaunchPlan`], prefixed to the
    ///   program+args before `process_group(0)` + spawn — so **every** confined
    ///   process flows through one place and none can bypass it.
    /// - `compose → Some(rp)` with **no backend** installed → the spawn **fails
    ///   closed** (ADR-0011 §5): a sandboxed service on a platform with no backend
    ///   never runs unconfined.
    /// - A `PolicyError` from `compose` (a malformed policy that slipped past
    ///   load-time validation) likewise **fails the spawn closed**.
    ///
    /// The structural dirs come from the spec, not the policy — `compose` folds the
    /// working dir + granted dirs into the composed grant as read-write (ADR-0011
    /// §4.3). The unsandboxed (empty-stack) path never builds them.
    ///
    /// The confine→group→spawn order keeps a confined child placed in its own
    /// tracked group exactly as an unconfined one is, preserving the deadline-race
    /// / kill-tree / spawn→register guarantees above.
    pub fn spawn_in_group(
        &self,
        token: &str,
        spec: &SpawnSpec,
        sandbox: &SandboxStack,
    ) -> std::io::Result<(Child, Pid)> {
        // Compose the opaque stack with the spec's structural dirs into the
        // effective policy, then route per ADR-0011 §7. An empty stack composes to
        // `None`: the plan is identity and the Command is exactly what the spec
        // described — the unconfined path, byte-for-byte unchanged. It binds nothing,
        // so it never reads the current directory the structural dirs resolve against.
        let dirs = if sandbox.0.is_empty() {
            SpawnDirs::default()
        } else {
            spec.spawn_dirs()?
        };
        let plan =
            match compose(sandbox, &dirs).map_err(|err| std::io::Error::other(err.to_string()))? {
                None => LaunchPlan::identity(),
                Some(resolved) => match &self.confiner {
                    // A backend is installed: translate the composed policy to a plan.
                    Some(confiner) => confiner
                        .confine(&resolved)
                        .map_err(|err| std::io::Error::other(err.to_string()))?,
                    // No backend on this platform, but the policy needs confinement:
                    // FAIL CLOSED (ADR-0011 §5) — never a silent unconfined fallback.
                    None => {
                        return Err(std::io::Error::other(
                            "sandbox confinement required but no backend is installed \
                         on this platform; refusing to spawn unconfined",
                        ))
                    }
                },
            };
        let mut command = spec.build(&plan);
        command.process_group(0);
        // Spawn under the groups lock so the child is registered atomically with its
        // birth (see `# Spawn→register atomicity`). `execve` can transiently return
        // `ETXTBSY` when a concurrent fork holds a writable fd to the target binary
        // (the write-then-exec TOCTOU — see `SPAWN_ETXTBSY_RETRIES`); retry the exec
        // a bounded number of times, dropping the lock across each backoff so a
        // concurrent `kill_all` is never stalled by the wait. A failed exec produces
        // no child, so nothing escapes tracking while the lock is briefly released.
        let mut attempts = 0;
        loop {
            let mut groups = lock(&self.groups);
            match command.spawn() {
                Ok(child) => {
                    let pgid = Pid::from_raw(child.id() as i32);
                    groups.push(Group {
                        token: token.to_string(),
                        pgid,
                    });
                    return Ok((child, pgid));
                }
                Err(e)
                    if e.raw_os_error() == Some(Errno::ETXTBSY as i32)
                        && attempts < SPAWN_ETXTBSY_RETRIES =>
                {
                    drop(groups);
                    attempts += 1;
                    std::thread::sleep(SPAWN_ETXTBSY_BACKOFF);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Build `spec`'s child in its own process group, register it under `token`,
    /// wait for it (reaping it), then deregister it: the simple wait-to-completion
    /// counterpart to [`ChildProcessGroups::output_tracked`] (which instead captures
    /// the child's output).
    ///
    /// Retained as a deliberate symmetric spawn primitive even though no production
    /// caller currently needs the plain wait-and-discard form — the `run_cmd` shell
    /// path drives spawn/wait/drain/deregister itself (it streams + prefixes the
    /// child's output line-by-line, which a single `wait` cannot do) and the worktree
    /// `git` path uses `output_tracked`. The chokepoint's own tests exercise it as the
    /// spawn → wait → deregister convenience those production paths now inline.
    ///
    /// The child is reaped here, so a concurrent [`ChildProcessGroups::kill_all`] /
    /// [`ProcessGroups::kill_group`] can see the group disappear. `sandbox` is the
    /// run's confinement [`SandboxStack`] (empty ⇒ unsandboxed), composed + applied
    /// at the chokepoint.
    pub fn run_tracked(
        &self,
        token: &str,
        spec: &SpawnSpec,
        sandbox: &SandboxStack,
    ) -> std::io::Result<ExitStatus> {
        let (mut child, pgid) = self.spawn_in_group(token, spec, sandbox)?;
        let status = child.wait();
        self.deregister(pgid);
        status
    }

    /// Like [`ChildProcessGroups::run_tracked`] but capturing the child's output (the
    /// worktree adapter needs git's stderr to build a diagnostic on failure).
    /// The `spec`'s [`SpawnStdio`] selects the capture wiring; this owns the
    /// `Command`, the process group, and registration. `sandbox` is the
    /// confinement [`SandboxStack`] applied at the chokepoint (the worktree
    /// adapter's own git spawns pass an **empty** stack — they are afkd's
    /// infrastructure, not the confined agent workload).
    pub fn output_tracked(
        &self,
        token: &str,
        spec: &SpawnSpec,
        sandbox: &SandboxStack,
    ) -> std::io::Result<Output> {
        let (child, pgid) = self.spawn_in_group(token, spec, sandbox)?;
        let output = child.wait_with_output();
        self.deregister(pgid);
        output
    }

    /// SIGKILL **one** group, by pgid — the caller-scoped sibling of the
    /// token-scoped [`ProcessGroups::kill_group_now`]. Best-effort: a group already
    /// gone errors and is ignored.
    ///
    /// Inherent rather than a `ProcessGroups` method, and precise rather than
    /// token-scoped, because of what a run token actually covers: an `in_parallel`
    /// fans its branches under the **one** `ctx.run_token`, so a step that tore its
    /// own child down by token would SIGKILL whatever a sibling branch was running.
    /// The caller that wants this is a per-invocation child of a single step (a
    /// `run_plugin` dispatch) that has already given its answer, or forfeited it, and
    /// so has no side effect left to flush — the one condition that selects an
    /// immediate kill over [`ProcessGroups::kill_group`]'s escalation ladder, which
    /// would otherwise hold the step for seconds on a child that ignores SIGINT.
    pub fn kill_pgid_now(&self, pgid: Pid) {
        let _ = killpg(pgid, Signal::SIGKILL);
    }

    /// The groups registered under `token` or a token derived from it
    /// ([`RunToken::covers`]), collected so no signal is sent under the lock.
    fn covered(&self, token: &str) -> Vec<Pid> {
        lock(&self.groups)
            .iter()
            .filter(|g| RunToken::covers(token, &g.token))
            .map(|g| g.pgid)
            .collect()
    }
}

impl ProcessGroups for ChildProcessGroups {
    /// Stop every group registered under `token` with the escalating signal
    /// sequence — the per-agent deadline cut-short path the engine drives
    /// (ADR-0006 OQ1: the engine owns the deadline race and calls this on
    /// expiry; the worker provider only registers its group so this can reach it).
    fn kill_group(&self, token: &str) {
        for pgid in self.covered(token) {
            escalate(pgid);
        }
    }

    /// SIGKILL every group registered under `token` immediately — the
    /// operator-confirmed force-stop path (ADR-0026). Structurally [`Self::kill_all`]
    /// filtered by `token`: no escalation grace, so a killed agent gets no window
    /// to finish a side effect. Best-effort — a group already gone errors and is
    /// ignored.
    fn kill_group_now(&self, token: &str) {
        for group in lock(&self.groups)
            .iter()
            .filter(|g| RunToken::covers(token, &g.token))
        {
            let _ = killpg(group.pgid, Signal::SIGKILL);
        }
    }

    /// SIGTERM, then SIGKILL after `grace`, every group under `token` — a cancelled
    /// `parallel` branch's. The ladders run one thread per group, so a group that
    /// ignores SIGTERM does not hold the others' signals back by its grace.
    fn terminate_group(&self, token: &str, grace: Duration) {
        let targets = self.covered(token);
        std::thread::scope(|scope| {
            for pgid in targets {
                scope.spawn(move || terminate(pgid, grace));
            }
        });
    }

    fn kill_all(&self) {
        for group in lock(&self.groups).iter() {
            // Forced shutdown: a single SIGKILL to every tracked group so no
            // child outlives the parent. Best-effort — a group already gone
            // simply errors and is ignored.
            let _ = killpg(group.pgid, Signal::SIGKILL);
        }
    }

    /// Whether a group `service` launched detached is still alive — probed with
    /// signal 0, as the escalation ladder probes, so `EPERM` reads as alive. A group
    /// found gone is pruned on the way.
    fn keeps_detached_alive(&self, service: &str) -> bool {
        let mut detached = lock(&self.detached);
        detached.retain(|(_, pgid)| group_present(*pgid));
        detached.iter().any(|(owner, _)| owner == service)
    }
}

/// The three operations the escalation driver needs, behind a seam so the
/// per-gap grace policy and early-exit loop are testable without real signals,
/// processes, or sleeps (ADR-0037). Production is [`RealOps`]; tests supply a fake
/// that records the signals sent and the graces requested.
trait EscalationOps {
    /// Whether the group still has any process (the signal-0 probe in production).
    fn present(&self) -> bool;
    /// Send `signal` to the whole group.
    fn signal(&self, signal: Signal);
    /// Wait up to `grace` for the group to disappear; `true` if it did.
    fn wait_until_gone(&self, grace: Duration) -> bool;
}

/// Escalate one group up the ladder `signals`: each signal in turn, the matching
/// per-gap grace of `graces` after each (but the last), stopping the instant the group
/// is gone. A pure driver over [`EscalationOps`] so the policy is testable;
/// [`escalate`] and [`terminate`] run it against the real operations.
fn run_escalation(ops: &impl EscalationOps, signals: &[Signal], graces: &[Duration]) {
    for (i, signal) in signals.iter().enumerate() {
        if !ops.present() {
            return;
        }
        ops.signal(*signal);
        match graces.get(i) {
            Some(grace) => {
                if ops.wait_until_gone(*grace) {
                    return;
                }
            }
            // After the final SIGKILL: nothing escalates past it, so there is no
            // gap to wait out (the 3-gaps framing that bounds the worst case).
            None => return,
        }
    }
}

/// Run the escalation on one real group through the [`ProcessGroups::kill_group`]
/// path: drive [`run_escalation`] against the live `killpg`/probe operations.
fn escalate(pgid: Pid) {
    run_escalation(&RealOps(pgid), &ESCALATION, &GRACES);
}

/// Stop one real group the way a timed-out `sh(...)` call's is stopped: SIGTERM, then
/// SIGKILL after `grace` if it is still there ([`TERMINATE`]).
pub(crate) fn terminate(pgid: Pid, grace: Duration) {
    run_escalation(&RealOps(pgid), &TERMINATE, &[grace]);
}

/// The production [`EscalationOps`]: real `killpg` signals and a polled wait over
/// one group id.
struct RealOps(Pid);

impl EscalationOps for RealOps {
    fn present(&self) -> bool {
        group_present(self.0)
    }

    fn signal(&self, signal: Signal) {
        let _ = killpg(self.0, signal);
    }

    /// Poll up to `grace` for the group to disappear; `true` if it did. The
    /// [`POLL`] early-exit loop is preserved verbatim, so escalation stops promptly
    /// rather than idling out the full grace.
    fn wait_until_gone(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if !group_present(self.0) {
                return true;
            }
            std::thread::sleep(POLL);
        }
        !group_present(self.0)
    }
}

/// Whether any process still exists in `pgid`'s group (signal 0 probe).
///
/// `ESRCH` means the group is gone; any other error (e.g. `EPERM`) means it
/// still exists but we may not signal it, so it counts as present.
fn group_present(pgid: Pid) -> bool {
    !matches!(killpg(pgid, None::<Signal>), Err(Errno::ESRCH))
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_config::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_engine::sandbox::SandboxPolicy;
    use afkd_sandbox::{ConfinementError, ResolvedPolicy};
    use std::sync::Mutex as StdMutex;
    use std::thread;

    /// A single-element stack whose attachment sets `network none` — a non-empty
    /// stack that `compose` reduces to a real `ResolvedPolicy` (`Some`), so the
    /// confined path is exercised. (An *empty* stack composes to `None` ⇒
    /// unconfined.)
    fn sandboxed_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("none".into())),
                block: None,
            },
        ]))])
    }

    /// A test [`Confiner`] returning a NON-EMPTY launch plan — a fake launcher
    /// script that, when prepended at the chokepoint, `touch`es a marker file and
    /// then execs the original program+args. Observing the marker proves the
    /// launcher prefix was actually applied to the spawned argv; recording the
    /// composed policy proves `compose` ran and reached the port. This stands in
    /// for the real backend, which returns a real isolation launcher.
    struct MarkingConfiner {
        seen: Arc<StdMutex<Vec<ResolvedPolicy>>>,
        launcher: std::path::PathBuf,
    }

    impl Confiner for MarkingConfiner {
        fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            self.seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(policy.clone());
            Ok(LaunchPlan {
                launcher: vec![self.launcher.to_string_lossy().into_owned()],
                env: Vec::new(),
            })
        }
    }

    /// Write an executable launcher script that creates `marker` then execs its
    /// arguments — the fake isolation launcher a [`MarkingConfiner`] prepends.
    ///
    /// The write handle is fsync'd and dropped *before* `chmod`, shrinking the
    /// window in which a concurrent fork could inherit a still-open write fd to
    /// the script (the `ETXTBSY` race); the bounded retry in
    /// [`ChildProcessGroups::spawn_in_group`] closes the rest of that window.
    fn write_launcher(dir: &std::path::Path, marker: &std::path::Path) -> std::path::PathBuf {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-confiner");
        let mut file = std::fs::File::create(&script).unwrap();
        write!(
            file,
            "#!/bin/sh\ntouch '{}'\nexec \"$@\"\n",
            marker.display()
        )
        .unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// The chokepoint composes the stack, then applies the confiner's launch plan —
    /// prepending its launcher to the program+args — before placing the child in
    /// its group: the launcher runs (its marker appears), the original program
    /// still runs, and the **composed** policy reached the port.
    #[test]
    fn spawn_in_group_composes_then_applies_the_launch_plan() {
        let dir = tempfile::TempDir::new().unwrap();
        let marker = dir.path().join("confined");
        let launcher = write_launcher(dir.path(), &marker);
        let ran = dir.path().join("original-ran");
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let process_groups = ChildProcessGroups::with_confiner(Box::new(MarkingConfiner {
            seen: Arc::clone(&seen),
            launcher,
        }));

        let stack = sandboxed_stack();
        // Original program is `touch <ran>`: under the launcher it becomes
        // `fake-confiner touch <ran>`, so BOTH markers should appear.
        let spec = SpawnSpec::new("touch")
            .arg(&ran)
            .stdio(SpawnStdio::PipedCapture);
        // This test exec's a freshly-written launcher *script*, so under heavy
        // parallel test load a concurrent fork can momentarily hold a write fd to
        // it and `execve` fails with `ETXTBSY` ("text file busy"). The chokepoint
        // now absorbs that transient race internally (see `SPAWN_ETXTBSY_RETRIES`),
        // so a single call launches deterministically — no test-level retry.
        process_groups
            .run_tracked("run-c", &spec, &stack)
            .expect("ran under launcher");

        assert!(marker.exists(), "the launcher prefix was applied and ran");
        assert!(
            ran.exists(),
            "the original program still ran after the launcher"
        );
        // The port saw the composed policy: `network none` with no fs grant (no
        // structural dirs on this spec) — proof `compose` ran before `confine`.
        // `compose`/`confine` run once per call (the ETXTBSY retry re-execs only,
        // not the compose), so the port is consulted exactly once here; assert on
        // every recorded policy regardless of count.
        let recorded = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!recorded.is_empty(), "the port saw the composed policy");
        assert!(
            recorded
                .iter()
                .all(|p| p.network == afkd_sandbox::NetworkMode::None),
            "every composed policy reaching the port is `network none`"
        );
    }

    /// The confiner's launch-plan **env additions** are folded into the child's
    /// environment at the chokepoint (ADR-0008 §7 — the one place a `Command` is
    /// born): a plan carrying `env` but an empty launcher still exports its vars, so
    /// the spawned program observes them. Proven by having the program write the
    /// plan-supplied var to a file and reading it back.
    #[test]
    fn spawn_in_group_applies_the_launch_plan_env() {
        struct EnvConfiner;
        impl Confiner for EnvConfiner {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                Ok(LaunchPlan {
                    launcher: Vec::new(),
                    env: vec![("AFKD_PLAN_ENV".into(), "applied".into())],
                })
            }
        }
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path().join("plan-env");
        let process_groups = ChildProcessGroups::with_confiner(Box::new(EnvConfiner));
        let spec = SpawnSpec::new("sh")
            .arg("-c")
            .arg(format!(
                "printf %s \"$AFKD_PLAN_ENV\" > '{}'",
                out.display()
            ))
            .stdio(SpawnStdio::PipedCapture);
        process_groups
            .run_tracked("run-e", &spec, &sandboxed_stack())
            .expect("ran under plan env");
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "applied",
            "the launch plan's env addition reached the child"
        );
    }

    /// A confined spawn's structural dirs reach the backend **absolute**, resolved
    /// against the current directory: a service with no `work_dir` runs in `.`, and a
    /// worktree copy under it is `./.afkd/…`. Handed on as written, `bwrap --bind . .`
    /// mounts the host cwd over the sandbox's `/`, hiding every read-only grant.
    #[test]
    fn a_relative_structural_dir_reaches_the_backend_absolute() {
        struct Recording(Arc<StdMutex<Vec<ResolvedPolicy>>>);
        impl Confiner for Recording {
            fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                self.0
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(policy.clone());
                Ok(LaunchPlan::identity())
            }
        }
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let process_groups =
            ChildProcessGroups::with_confiner(Box::new(Recording(Arc::clone(&seen))));
        let spec = SpawnSpec::new("true")
            .current_dir(".")
            .granted_dirs(vec![PathBuf::from(
                "./.afkd/worktrees/wörker/261018-073511",
            )])
            .read_only_carveouts(vec![PathBuf::from(
                "./.afkd/worktrees/wörker/261018-073511/.git/hooks",
            )])
            .stdio(SpawnStdio::PipedCapture);
        process_groups
            .run_tracked("run-r", &spec, &sandboxed_stack())
            .expect("ran confined");

        let cwd = std::env::current_dir().expect("the test's current directory");
        let recorded = seen.lock().unwrap_or_else(|p| p.into_inner());
        let paths: Vec<PathBuf> = recorded[0].fs.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(
            paths,
            vec![
                cwd.clone(),
                cwd.join(".afkd/worktrees/wörker/261018-073511"),
                cwd.join(".afkd/worktrees/wörker/261018-073511/.git/hooks"),
            ],
            "every structural dir is bound at its absolute path, `.` components dropped"
        );
    }

    /// An **empty** stack composes to `None` ⇒ unconfined: no launcher is
    /// prepended even with a backend installed, so the program runs exactly as
    /// configured (byte-for-byte the no-sandbox behavior — no regression).
    #[test]
    fn empty_stack_is_unconfined_even_with_a_backend() {
        let dir = tempfile::TempDir::new().unwrap();
        let marker = dir.path().join("never");
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let launcher = write_launcher(dir.path(), &marker);
        let process_groups = ChildProcessGroups::with_confiner(Box::new(MarkingConfiner {
            seen: Arc::clone(&seen),
            launcher,
        }));
        let spec = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        // Empty stack ⇒ compose → None ⇒ identity: the confiner is never consulted.
        process_groups
            .run_tracked("run-x", &spec, &SandboxStack::default())
            .expect("ran true");
        assert!(!marker.exists(), "empty stack must prepend no launcher");
        assert!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).is_empty(),
            "the confiner is not consulted for an unsandboxed spawn"
        );
    }

    #[test]
    fn spawn_dirs_carry_the_run_context_for_late_binding() {
        // ADR-0011 §4.3: the chokepoint hands the run CONTEXT down on `SpawnDirs` so the
        // composer can late-bind a deferred `@{run:scratch_dir}` sandbox path to this
        // run's real scratch dir. It rides separately from the child `env` — built from
        // the `RunContext`, keyed by context key — so an `env { AFKD_SCRATCH_DIR "…" }`
        // override cannot reach it. Proves the spawn wiring carries it, not that the
        // composer resolves it (that is the `afkd-sandbox` unit test's job).
        let spec = SpawnSpec::new("true")
            .sandbox_context(BTreeMap::from([(
                "scratch_dir".to_string(),
                "/home/u/.local/state/afkd/runs/build/RUN_ID".to_string(),
            )]))
            .envs([("AFKD_SCRATCH_DIR", "/tmp/bogus-override")]);
        let dirs = spec
            .spawn_dirs()
            .expect("the current directory is readable");
        assert_eq!(
            dirs.context.get("scratch_dir").map(String::as_str),
            Some("/home/u/.local/state/afkd/runs/build/RUN_ID"),
            "the composer receives the run context, not the child env"
        );
        assert!(
            !dirs.context.contains_key("AFKD_SCRATCH_DIR"),
            "the child-env override is not in the context map"
        );
    }

    #[test]
    fn has_confiner_reflects_construction() {
        // ADR-0028: `has_confiner` reports presence only — `new()` installs none,
        // `with_confiner(_)` installs one. The cold-reload build path reads this to
        // refuse a reload that newly needs confinement the chokepoint lacks.
        struct NoopConfiner;
        impl Confiner for NoopConfiner {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                Ok(LaunchPlan::default())
            }
        }
        assert!(
            !ChildProcessGroups::new().has_confiner(),
            "new() installs no confiner"
        );
        assert!(
            ChildProcessGroups::with_confiner(Box::new(NoopConfiner)).has_confiner(),
            "with_confiner(_) installs one"
        );
    }

    /// A non-empty stack with **no backend installed** fails the spawn closed
    /// (ADR-0011 §5): the chokepoint refuses to run unconfined rather than silently
    /// dropping the sandbox.
    #[test]
    fn sandboxed_spawn_with_no_backend_fails_closed() {
        let process_groups = ChildProcessGroups::new(); // no confiner installed
        let spec = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        let err = process_groups
            .run_tracked("run-n", &spec, &sandboxed_stack())
            .expect_err("a sandboxed spawn with no backend must fail closed");
        assert!(err.to_string().contains("no backend is installed"), "{err}");
    }

    /// A backend that rejects the composed policy fails the spawn closed (ADR-0011
    /// §5): the chokepoint surfaces the [`ConfinementError`] as an I/O error rather
    /// than silently under-confining.
    #[test]
    fn a_rejecting_confiner_fails_the_spawn_closed() {
        struct Rejecter;
        impl Confiner for Rejecter {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                Err(ConfinementError::new("cannot honor on this platform"))
            }
        }
        let process_groups = ChildProcessGroups::with_confiner(Box::new(Rejecter));
        let spec = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        let err = process_groups
            .run_tracked("run-r", &spec, &sandboxed_stack())
            .expect_err("rejected policy must fail the spawn");
        assert!(err.to_string().contains("cannot honor"));
    }

    /// A fake [`EscalationOps`] recording every signal sent and every grace asked
    /// to wait, so the per-gap policy and early-exit are asserted with no real
    /// signals, processes, or sleeps (ADR-0037). `gone_after` controls when the
    /// (fake) group "disappears": `None` ⇒ it never goes (drive the full ladder);
    /// `Some(n)` ⇒ `wait_until_gone` returns `true` on its `n`-th call.
    struct FakeOps {
        gone_after: Option<usize>,
        signals: StdMutex<Vec<Signal>>,
        graces: StdMutex<Vec<Duration>>,
        waits: StdMutex<usize>,
    }

    impl FakeOps {
        fn new(gone_after: Option<usize>) -> Self {
            Self {
                gone_after,
                signals: StdMutex::new(Vec::new()),
                graces: StdMutex::new(Vec::new()),
                waits: StdMutex::new(0),
            }
        }

        fn signals(&self) -> Vec<Signal> {
            self.signals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }

        fn graces(&self) -> Vec<Duration> {
            self.graces
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    impl EscalationOps for FakeOps {
        fn present(&self) -> bool {
            // The driver probes `present` before each signal; the fake group is
            // present until a `wait_until_gone` reports it gone (tracked by count).
            match self.gone_after {
                Some(n) => *self.waits.lock().unwrap_or_else(|p| p.into_inner()) < n,
                None => true,
            }
        }

        fn signal(&self, signal: Signal) {
            self.signals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(signal);
        }

        fn wait_until_gone(&self, grace: Duration) -> bool {
            self.graces
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(grace);
            let mut waits = self.waits.lock().unwrap_or_else(|p| p.into_inner());
            *waits += 1;
            matches!(self.gone_after, Some(n) if *waits >= n)
        }
    }

    /// A group that never goes drives the full ladder — the signal
    /// order is exactly `[SIGINT, SIGINT, SIGTERM, SIGKILL]` (unchanged) and the
    /// recorded graces are exactly the per-gap `[5s, 1s, 1s]`, summing to the 7 s
    /// worst-case bound (no grace follows the final SIGKILL).
    #[test]
    fn escalation_uses_the_per_gap_grace_and_signal_order() {
        let ops = FakeOps::new(None);
        run_escalation(&ops, &ESCALATION, &GRACES);
        assert_eq!(
            ops.signals(),
            vec![
                Signal::SIGINT,
                Signal::SIGINT,
                Signal::SIGTERM,
                Signal::SIGKILL
            ]
        );
        let graces = ops.graces();
        assert_eq!(
            graces,
            vec![
                Duration::from_secs(5),
                Duration::from_secs(1),
                Duration::from_secs(1)
            ]
        );
        assert_eq!(graces.iter().sum::<Duration>(), Duration::from_secs(7));
    }

    /// A group already gone *before the first signal* sends nothing at all — the
    /// `present()` probe at the top of the loop short-circuits the ladder, so no
    /// signal and no grace is ever recorded (`gone_after: Some(0)` reports the fake
    /// group absent from the very first probe).
    #[test]
    fn escalation_sends_nothing_when_the_group_is_already_gone() {
        let ops = FakeOps::new(Some(0));
        run_escalation(&ops, &ESCALATION, &GRACES);
        assert!(
            ops.signals().is_empty(),
            "an already-gone group is never signalled"
        );
        assert!(
            ops.graces().is_empty(),
            "an already-gone group is never waited on"
        );
    }

    /// Escalation stops the instant the group is gone — a group that exits on
    /// the first SIGINT gets exactly one signal (`[SIGINT]`) and one grace (`[5s]`)
    /// requested; no further signals are sent.
    #[test]
    fn escalation_stops_early_when_the_group_is_gone() {
        let ops = FakeOps::new(Some(1));
        run_escalation(&ops, &ESCALATION, &GRACES);
        assert_eq!(ops.signals(), vec![Signal::SIGINT]);
        assert_eq!(ops.graces(), vec![Duration::from_secs(5)]);
    }

    /// A group that survives both SIGINTs but exits during the SIGTERM grace stops
    /// at the **middle** rung: signals `[SIGINT, SIGINT, SIGTERM]` are sent, all
    /// three graces `[5s, 1s, 1s]` are waited (the group only goes on the third),
    /// and the final SIGKILL is never reached. This exercises the early-exit at a
    /// non-boundary rung, between the "gone on first" and "never goes" cases.
    #[test]
    fn escalation_stops_at_the_sigterm_rung_when_the_group_exits_then() {
        let ops = FakeOps::new(Some(3));
        run_escalation(&ops, &ESCALATION, &GRACES);
        assert_eq!(
            ops.signals(),
            vec![Signal::SIGINT, Signal::SIGINT, Signal::SIGTERM],
            "escalation stops at SIGTERM, never reaching SIGKILL"
        );
        assert_eq!(
            ops.graces(),
            vec![
                Duration::from_secs(5),
                Duration::from_secs(1),
                Duration::from_secs(1)
            ]
        );
    }

    /// A timed-out `sh`'s ladder: SIGTERM, the one grace, then SIGKILL, for a group
    /// that ignores SIGTERM; a group that goes on SIGTERM gets nothing more.
    #[test]
    fn terminate_sends_sigterm_then_sigkill_after_its_grace() {
        let grace = Duration::from_secs(10);
        let ops = FakeOps::new(None);
        run_escalation(&ops, &TERMINATE, &[grace]);
        assert_eq!(ops.signals(), vec![Signal::SIGTERM, Signal::SIGKILL]);
        assert_eq!(ops.graces(), vec![grace]);

        let ops = FakeOps::new(Some(1));
        run_escalation(&ops, &TERMINATE, &[grace]);
        assert_eq!(ops.signals(), vec![Signal::SIGTERM]);
        assert_eq!(ops.graces(), vec![grace]);
    }

    /// Spawn a long `sleep` in its own group and verify [`ProcessGroups::kill_group`]
    /// escalation actually terminates the whole tree (bounded, fast: the first
    /// SIGINT ends `sleep`, and a reaper thread reaps it so the group is seen
    /// gone well within the grace).
    #[test]
    fn kill_group_escalation_terminates_a_real_subprocess() {
        let process_groups = ChildProcessGroups::new();
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pgid = Pid::from_raw(child.id() as i32);
        process_groups.register("run-1", pgid);

        // A reaper, mirroring the worker's: it reaps the child once signalled,
        // which is what lets the existence probe see the group disappear.
        let reaper = thread::spawn(move || child.wait());

        process_groups.kill_group("run-1");
        let status = reaper.join().expect("reaper joins").expect("waited");
        process_groups.deregister(pgid);

        assert!(!status.success(), "killed sleep must not exit success");
        assert!(!group_present(pgid), "group must be gone after kill_group");
    }

    /// The operator-confirmed force-stop ([`ProcessGroups::kill_group_now`]) must
    /// SIGKILL the named token's group **immediately** and leave every other
    /// token's group alive — it is token-scoped, unlike `kill_all`. Spawn two
    /// real `sleep` groups under different tokens, `kill_group_now` one, and
    /// assert only that one dies.
    #[test]
    fn kill_group_now_kills_only_the_named_token() {
        let process_groups = ChildProcessGroups::new();

        let spawn = |token: &str| {
            let mut cmd = Command::new("sleep");
            cmd.arg("30")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            let child = cmd.spawn().expect("spawn sleep");
            let pgid = Pid::from_raw(child.id() as i32);
            process_groups.register(token, pgid);
            (child, pgid)
        };
        let (target, target_pgid) = spawn("run-target");
        let (spared, spared_pgid) = spawn("run-spared");

        // A reaper for the target so its SIGKILL is reaped and the probe sees ESRCH.
        let reaper = thread::spawn(move || {
            let mut target = target;
            target.wait()
        });

        process_groups.kill_group_now("run-target");
        let status = reaper.join().expect("reaper joins").expect("waited");

        assert!(!status.success(), "SIGKILLed sleep must not exit success");
        assert!(
            RealOps(target_pgid).wait_until_gone(GRACES[0]),
            "the named token's group must be gone after kill_group_now"
        );
        assert!(
            group_present(spared_pgid),
            "another token's group must survive a scoped kill_group_now"
        );

        // Teardown: reap the spared group so the test leaves nothing behind.
        process_groups.kill_all();
        let mut spared = spared;
        let _ = spared.wait();
        process_groups.deregister(target_pgid);
        process_groups.deregister(spared_pgid);
    }

    /// A long `sleep` in its own group, registered under `token`.
    fn tracked_sleep(process_groups: &ChildProcessGroups, token: &str) -> (Child, Pid) {
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let child = cmd.spawn().expect("spawn sleep");
        let pgid = Pid::from_raw(child.id() as i32);
        process_groups.register(token, pgid);
        (child, pgid)
    }

    /// A cancelled `parallel` branch's ladder ([`ProcessGroups::terminate_group`])
    /// reaches a group registered under a token derived from the one it names, and
    /// spares a token that merely starts with the same characters.
    #[test]
    fn terminate_group_reaches_a_derived_token_and_spares_a_lookalike() {
        let process_groups = ChildProcessGroups::new();
        let (branch, branch_pgid) = tracked_sleep(&process_groups, "run-1+1");
        let (mut lookalike, lookalike_pgid) = tracked_sleep(&process_groups, "run-10");
        let reaper = thread::spawn(move || {
            let mut branch = branch;
            branch.wait()
        });

        process_groups.terminate_group("run-1", Duration::from_secs(5));
        let status = reaper.join().expect("reaper joins").expect("waited");

        assert!(!status.success(), "a SIGTERMed sleep must not exit success");
        assert!(
            !group_present(branch_pgid),
            "the branch's group must be gone"
        );
        assert!(
            group_present(lookalike_pgid),
            "`run-10` is not derived from `run-1` and must survive"
        );

        let _ = killpg(lookalike_pgid, Signal::SIGKILL);
        let _ = lookalike.wait();
        process_groups.deregister(branch_pgid);
        process_groups.deregister(lookalike_pgid);
    }

    /// The force-stop ([`ProcessGroups::kill_group_now`]) of a run reaches the groups
    /// its `parallel` branches registered under their own tokens.
    #[test]
    fn kill_group_now_reaches_a_branch_group() {
        let process_groups = ChildProcessGroups::new();
        let (mut branch, branch_pgid) = tracked_sleep(&process_groups, "run-1+2");

        process_groups.kill_group_now("run-1");
        let status = branch.wait().expect("waited");

        assert!(!status.success(), "a SIGKILLed sleep must not exit success");
        assert!(
            !group_present(branch_pgid),
            "the branch's group must be gone"
        );
        process_groups.deregister(branch_pgid);
    }

    /// Forced shutdown (the second interrupt) must kill the whole spawned
    /// **process tree**, not just the direct
    /// child. Spawn a shell that backgrounds a grandchild
    /// `sleep` into the same group, track it through the one spawn seam, then
    /// [`ProcessGroups::kill_all`] and assert the entire group is gone (bounded:
    /// SIGKILL is immediate; a reaper reaps the shell so the probe sees ESRCH).
    #[test]
    fn kill_all_kills_the_spawned_child_process_tree() {
        let process_groups = ChildProcessGroups::new();
        // `sleep 30 & wait` => the shell (direct child) plus a grandchild sleep,
        // both in the new process group: a real two-process tree to kill.
        let spec = SpawnSpec::new("sh")
            .arg("-c")
            .arg("sleep 30 & wait")
            .stdio(SpawnStdio::PipedCapture);
        let (mut child, pgid) = process_groups
            .spawn_in_group("run-1", &spec, &SandboxStack::default())
            .expect("spawn shell tree");
        assert!(group_present(pgid), "tree must be alive before kill_all");

        // A reaper, mirroring the worker's, so the SIGKILLed shell is reaped and
        // the group is seen to disappear.
        let reaper = thread::spawn(move || child.wait());

        process_groups.kill_all();
        let status = reaper.join().expect("reaper joins").expect("waited");
        process_groups.deregister(pgid);

        assert!(!status.success(), "SIGKILLed tree must not exit success");
        assert!(
            RealOps(pgid).wait_until_gone(GRACES[0]),
            "the whole process group/tree must be gone after kill_all"
        );
    }

    /// The quit's "goes last" probe (ADR-0026, 2026-10-07): a group a service launched
    /// detached keeps that service alive-outside-afkd while it lives, for that service
    /// alone, and stops counting once it is gone.
    #[test]
    fn keeps_detached_alive_tracks_a_live_detached_group() {
        let process_groups = ChildProcessGroups::new();
        let spec = SpawnSpec::new("sleep")
            .arg("30")
            .stdio(SpawnStdio::PipedCapture);
        let (mut child, pgid) = process_groups
            .spawn_in_group("run-bot", &spec, &SandboxStack::default())
            .expect("spawn sleep");
        assert!(
            !process_groups.keeps_detached_alive("butler::brain"),
            "not marked yet"
        );
        process_groups.mark_detached("butler::brain", pgid);
        assert!(process_groups.keeps_detached_alive("butler::brain"));
        assert!(
            !process_groups.keeps_detached_alive("butler::brain.1"),
            "another service keeps nothing alive",
        );

        let _ = killpg(pgid, Signal::SIGKILL);
        let _ = child.wait();
        process_groups.deregister(pgid);
        assert!(
            !process_groups.keeps_detached_alive("butler::brain"),
            "a dead group keeps nothing alive",
        );
        assert!(lock(&process_groups.detached).is_empty(), "and is pruned");
    }

    #[test]
    fn run_tracked_reaps_and_returns_status() {
        let process_groups = ChildProcessGroups::new();
        let ok = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        assert!(process_groups
            .run_tracked("run-x", &ok, &SandboxStack::default())
            .expect("ran")
            .success());

        let bad = SpawnSpec::new("false").stdio(SpawnStdio::PipedCapture);
        assert!(!process_groups
            .run_tracked("run-x", &bad, &SandboxStack::default())
            .expect("ran")
            .success());

        // Both children were deregistered on reap.
        assert!(lock(&process_groups.groups).is_empty());
    }

    #[test]
    fn kill_all_over_an_empty_registry_leaves_it_empty() {
        // The forced backstop runs on shutdown whether or not anything was ever
        // spawned. Over an empty registry it must be a no-op — no panic, and the
        // registry it drains is still empty afterwards, so a later spawn is not
        // registered into a poisoned or half-drained list.
        let process_groups = ChildProcessGroups::new();
        assert!(lock(&process_groups.groups).is_empty(), "nothing spawned");
        process_groups.kill_all();
        assert!(
            lock(&process_groups.groups).is_empty(),
            "the registry is still empty after a no-op kill_all"
        );
    }

    /// Plant an `+x` `exit 0` script and return it alongside a **writable** handle
    /// held open on it. Linux `execve` returns `ETXTBSY` while any process holds a
    /// write fd to the target, so this deterministically reproduces the
    /// write-then-exec race the chokepoint's retry absorbs — no timing dependence.
    fn busy_script(dir: &std::path::Path) -> (std::path::PathBuf, std::fs::File) {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("busy-exec");
        let mut file = std::fs::File::create(&script).unwrap();
        write!(file, "#!/bin/sh\nexit 0\n").unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Re-open for writing and keep the handle: `execve` sees the file busy.
        let busy = std::fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .unwrap();
        (script, busy)
    }

    /// The chokepoint retries past a **transient** `ETXTBSY`: hold a write fd open,
    /// release it ~50 ms in (well inside the ~500 ms retry ceiling), and the spawn
    /// still succeeds — proving it re-execs through the busy window rather than
    /// failing on the first attempt.
    ///
    /// The 50 ms is a **wall-clock fixture, not an ordering sleep**: the contract is
    /// a retry window that must close *during* the call, so the busy window is the
    /// subject under test. Rendezvousing on an event instead would let the drop land
    /// before the first `execve` and make the test silently vacuous, and there is no
    /// observable "first attempt failed" event to wait on without adding a
    /// production seam. Do not "fix" this into a barrier.
    #[test]
    fn spawn_in_group_retries_past_a_transient_etxtbsy() {
        let dir = tempfile::TempDir::new().unwrap();
        let (script, busy) = busy_script(dir.path());
        // Release the write fd after ~50 ms, unblocking `execve`.
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(busy);
        });

        let process_groups = ChildProcessGroups::new();
        let spec = SpawnSpec::new(script.as_os_str()).stdio(SpawnStdio::PipedCapture);
        let status = process_groups
            .run_tracked("run-busy", &spec, &SandboxStack::default())
            .expect("spawn retries through the transient ETXTBSY window");
        assert!(status.success(), "the released script runs to `exit 0`");

        releaser.join().unwrap();
        assert!(
            lock(&process_groups.groups).is_empty(),
            "child deregistered"
        );
    }

    /// The retry is **bounded**: a `ETXTBSY` that never clears (the write fd is held
    /// for the whole call) surfaces the error after the bound is exhausted rather
    /// than looping forever.
    #[test]
    fn spawn_in_group_surfaces_a_persistent_etxtbsy() {
        let dir = tempfile::TempDir::new().unwrap();
        let (script, _busy) = busy_script(dir.path()); // `_busy` held for the call.

        let process_groups = ChildProcessGroups::new();
        let spec = SpawnSpec::new(script.as_os_str()).stdio(SpawnStdio::PipedCapture);
        let err = process_groups
            .spawn_in_group("run-busy", &spec, &SandboxStack::default())
            .expect_err("a persistent ETXTBSY is surfaced once the bound is spent");
        assert_eq!(
            err.raw_os_error(),
            Some(Errno::ETXTBSY as i32),
            "the exhausted retry returns the ETXTBSY error unchanged"
        );
        assert!(
            lock(&process_groups.groups).is_empty(),
            "a failed exec registers no group",
        );
    }
}
