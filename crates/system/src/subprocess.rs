//! The child process-group adapter [`ChildProcessGroups`] behind [`ProcessGroups`]: every
//! spawning adapter shares one, each child goes in its own process group registered as
//! `(run token, pgid)`, and that record is the single mechanism behind both the deadline
//! cut-short and the forced-shutdown kill, so no child outlives the daemon. Under
//! [`MemoryCeilings::Capped`] scopes each child also joins a systemd scope of its own before it
//! execs, capped at its sandbox's memory and swap ceiling or the default, and the scope ends
//! with the child; under [`MemoryCeilings::Remote`], a jail's, the daemon that runs the jail
//! makes the scope. A confined child starts with only the daemon's environment variables its
//! sandbox passes on.
//!
//! What a command, an agent or a plugin child starts ends with it. Its caller spawns it with
//! [`ChildProcessGroups::spawn_piped`] and ends it with [`ChildProcessGroups::end`], which
//! stops its group and then its scope, which a process cannot leave by itself.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use afkd_engine::context::RunToken;
use afkd_engine::process::ProcessGroups;
use afkd_engine::sandbox::{LaunchPlan, SandboxStack, SpawnDirs};
use afkd_engine::sync::lock;
use afkd_sandbox::{compose, Confiner, ResolvedPolicy};
use nix::errno::Errno;
use nix::sys::signal::{killpg, Signal};
pub use nix::unistd::Pid;

use crate::cgroup::{MemoryCeilings, OomKill, OpenLeaf};
use crate::piped::{self, PipedChild};

/// Bound on the `ETXTBSY` exec retry at the spawn chokepoint. `execve` fails with it
/// while any process holds a write fd to the binary, and a concurrent `fork()` briefly
/// inherits one to a just-written binary until the child execs. About 500 ms of retry
/// absorbs the window, as cargo, rustup and uv do for the same kernel race.
const SPAWN_ETXTBSY_RETRIES: u32 = 50;
const SPAWN_ETXTBSY_BACKOFF: Duration = Duration::from_millis(10);

/// How a [`SpawnSpec`]'s child wires its standard streams. The chokepoint builds the
/// `Command` from this intent, so a confinement launcher prefix can never strand a
/// caller's stdio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnStdio {
    /// Inherited stdio: a detached `sh` child nobody drains.
    Inherit,
    /// Null stdin, piped stdout and stderr, drained by the caller after exit: the worker
    /// launch, the worktree `git` path and the readiness probe. Null stdin, so an unattended
    /// child never blocks on input.
    PipedCapture,
    /// Piped stdout and stderr streamed line by line into the run's
    /// [`LogSink`](afkd_engine::log::LogSink), stdin inherited: the shell command path.
    PipedStreaming,
    /// All three piped, stdin a pipe the caller writes: the worker launch that sends its
    /// prompt there, for a run with an inbox or a prompt too long to be an argument. The
    /// caller must close stdin, since the child waits on EOF and would otherwise hang past
    /// the run.
    PipedDuplex,
    /// Null stdin and stdout, stderr inherited: a jail's child, which talks over its channel
    /// and whose own diagnostics reach the daemon's log.
    Quiet,
    /// Null stdin and stdout, stderr piped for the caller to drain: the child of a jail inside
    /// a jail, whose start failure its host reads from what the child wrote there.
    QuietPipedStderr,
}

/// A spawn request handed to the chokepoint: everything needed to build the `Command`
/// there, so confinement can prepend a launcher without losing a caller's stdio, env or
/// cwd.
pub struct SpawnSpec {
    /// The program to exec, before any launcher is prepended.
    program: OsString,
    /// The program's arguments.
    args: Vec<OsString>,
    /// The child's working directory, or `None` to inherit. A confining backend binds it only
    /// as the composed policy grants it, and shows it empty and unwritable where none does.
    cwd: Option<PathBuf>,
    /// Structural directories a confining backend binds read-write whatever the policy says.
    granted_dirs: Vec<PathBuf>,
    /// Subpaths of a granted dir forced read-only.
    read_only_carveouts: Vec<PathBuf>,
    /// Paths bound read-only where no grant of the composed policy reaches them.
    read_only_paths: Vec<PathBuf>,
    /// Environment variables set on top of what the child starts from: the daemon's whole
    /// environment, or for a confined spawn only the variables its sandbox passes on.
    env: BTreeMap<String, String>,
    /// The run context a deferred `@{run:KEY}` policy path late-binds against, built from
    /// the `RunContext` rather than the child env, so an `env` binding cannot move the
    /// sandbox boundary.
    context: BTreeMap<String, String>,
    /// How the child wires its standard streams.
    stdio: SpawnStdio,
    /// Descriptors the child inherits open, each close-on-exec here and cleared of it in that
    /// child only; the spec's copy closes when the spec drops.
    inherited_fds: Vec<OwnedFd>,
    /// Whether the child is a jail's `afkd jail-eval` process (see [`Self::jail_child`]).
    jail_child: bool,
}

// Leaves out the environment, which may carry a credential.
impl std::fmt::Debug for SpawnSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnSpec")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("granted_dirs", &self.granted_dirs)
            .field("read_only_carveouts", &self.read_only_carveouts)
            .field("read_only_paths", &self.read_only_paths)
            .field("context", &self.context)
            .field("stdio", &self.stdio)
            .field("jail_child", &self.jail_child)
            .finish_non_exhaustive()
    }
}

impl SpawnSpec {
    /// A spec to run `program`, inheriting the parent's stdio and working directory until
    /// refined, and its environment as far as [`ChildProcessGroups::spawn_in_group`] passes
    /// it on.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            granted_dirs: Vec::new(),
            read_only_carveouts: Vec::new(),
            read_only_paths: Vec::new(),
            env: BTreeMap::new(),
            context: BTreeMap::new(),
            stdio: SpawnStdio::Inherit,
            inherited_fds: Vec::new(),
            jail_child: false,
        }
    }

    /// Appends one argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends several arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Runs in `dir` (the call site's working directory).
    #[must_use]
    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Adds the structural granted directories a confining backend binds read-write.
    #[must_use]
    pub fn granted_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.granted_dirs = dirs;
        self
    }

    /// Adds the read-only carve-outs inside the read-write grant.
    #[must_use]
    pub fn read_only_carveouts(mut self, carveouts: Vec<PathBuf>) -> Self {
        self.read_only_carveouts = carveouts;
        self
    }

    /// Adds the paths a confining backend binds read-only where no grant reaches them, such
    /// as the program serving an agent's tools: see `SpawnDirs::read_only_paths`.
    #[must_use]
    pub fn read_only_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.read_only_paths = paths;
        self
    }

    /// Adds the given environment variables to the child.
    #[must_use]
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

    /// Sets the child's stdio intent (default [`SpawnStdio::Inherit`]).
    #[must_use]
    pub fn stdio(mut self, stdio: SpawnStdio) -> Self {
        self.stdio = stdio;
        self
    }

    /// Sets the run context a deferred `@{run:KEY}` policy path late-binds against.
    #[must_use]
    pub fn sandbox_context(mut self, context: BTreeMap<String, String>) -> Self {
        self.context = context;
        self
    }

    /// Has the child inherit `fd` open at the number it has here. The fd stays close-on-exec in
    /// this process, and only the forked child clears the flag before it execs, so a spawn
    /// running at the same time never inherits it. The spec closes its copy when it drops.
    #[must_use]
    pub fn inherit_fd(mut self, fd: OwnedFd) -> Self {
        self.inherited_fds.push(fd);
        self
    }

    /// Marks the child as a jail's `afkd jail-eval` process, the one process the jail's whole
    /// block runs in. The scopes it asks for its own spawns lower their ceilings to the jail's,
    /// so the chokepoint gives it a scope at the default ceiling, does not require the child to
    /// join it, and does not refuse the spawn for the jail's memory or swap ceiling on a host
    /// that cannot make cgroups. It plans through [`Confiner::confine_jail_child`], so a listed
    /// network reaches the child's own spawns.
    #[must_use]
    pub fn jail_child(mut self) -> Self {
        self.jail_child = true;
        self
    }

    /// The memory and swap ceilings, in bytes, `sandbox` composes to for this spec: `None` on
    /// an axis it sets none on, and both none for an unconfined stack.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] [`ChildProcessGroups::spawn_in_group`] would fail closed
    /// with before confining.
    pub fn ceilings(&self, sandbox: &SandboxStack) -> std::io::Result<(Option<u64>, Option<u64>)> {
        Ok(self
            .composed(sandbox)?
            .map_or((None, None), |policy| (policy.memory, policy.swap)))
    }

    /// The spec's structural spawn dirs for the confiner, each made absolute against this
    /// process's current directory: a backend binds them inside a fresh root, where a
    /// relative `.` would name that root rather than the spawn's directory. Fails when the
    /// current directory cannot be read, so the spawn fails closed.
    fn spawn_dirs(&self) -> std::io::Result<SpawnDirs> {
        let absolute = |dirs: &[PathBuf]| -> std::io::Result<Vec<PathBuf>> {
            dirs.iter().map(std::path::absolute).collect()
        };
        let working_dir = self.cwd.as_ref().map(std::path::absolute).transpose()?;
        Ok(SpawnDirs::new(working_dir, absolute(&self.granted_dirs)?)
            .with_carveouts(absolute(&self.read_only_carveouts)?)
            .with_read_only_paths(absolute(&self.read_only_paths)?)
            .with_context(self.context.clone()))
    }

    /// The policy `sandbox` composes to for this spec, or `None` for an unconfined spawn.
    /// Fails when the spec's dirs cannot be made absolute or the stack does not compose, so
    /// the spawn fails closed.
    fn composed(&self, sandbox: &SandboxStack) -> std::io::Result<Option<ResolvedPolicy>> {
        // An empty stack binds nothing, so it never reads the current directory.
        let dirs = if sandbox.0.is_empty() {
            SpawnDirs::default()
        } else {
            self.spawn_dirs()?
        };
        compose(sandbox, &dirs).map_err(|err| std::io::Error::other(err.to_string()))
    }

    /// The names of the daemon's environment variables a child spawned under `sandbox`
    /// starts from: `None` for an unconfined spawn, which inherits them all, else the
    /// composed policy's `env`.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] [`ChildProcessGroups::spawn_in_group`] would fail
    /// closed with before confining.
    pub fn passed_env(&self, sandbox: &SandboxStack) -> std::io::Result<Option<Vec<String>>> {
        Ok(self.composed(sandbox)?.map(|policy| policy.env))
    }

    /// The value of `name` the child gets, without spawning it: the spec's own value,
    /// else the daemon's, read through `daemon`, when `passed` (from
    /// [`Self::passed_env`]) is `None` or lists the name, else unset. The launch plan's
    /// variables are not included, since the confiner adds them only at the spawn.
    #[must_use]
    pub fn child_var(
        &self,
        passed: Option<&[String]>,
        name: &str,
        daemon: impl Fn(&str) -> Option<OsString>,
    ) -> Option<OsString> {
        if let Some(value) = self.env.get(name) {
            return Some(value.into());
        }
        match passed {
            Some(names) if !names.iter().any(|passed| passed == name) => None,
            _ => daemon(name),
        }
    }

    /// Builds the `Command` for this spec with `plan`'s launcher prefix and env additions;
    /// an identity plan builds exactly the `Command` the call site described. Stdio, cwd and
    /// env are applied here, after the launcher, so it can never strand them.
    ///
    /// `passed` is the whole of the daemon's environment a confined child starts from, the
    /// launcher included, so no value ever goes into an argv; `None` inherits all of it. The
    /// spec's own variables, then the plan's, are set on top either way.
    fn build(&self, plan: &LaunchPlan, passed: Option<&[(String, OsString)]>) -> Command {
        // A non-empty launcher execs its first element with the rest, then the original
        // program and args, after it.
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
        if let Some(passed) = passed {
            command.env_clear();
            for (key, value) in passed {
                command.env(key, value);
            }
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        // The launcher's own environment.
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
                // Stdin left inherited; only stdout and stderr are rewired for streaming.
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
            SpawnStdio::PipedDuplex => {
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
            }
            SpawnStdio::Quiet => {
                command.stdin(Stdio::null()).stdout(Stdio::null());
            }
            SpawnStdio::QuietPipedStderr => {
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
            }
        }
        if !self.inherited_fds.is_empty() {
            let raw: Vec<i32> = self.inherited_fds.iter().map(AsRawFd::as_raw_fd).collect();
            // SAFETY: the hook runs in the forked child before it execs, and does one
            // `fcntl(2)` per descriptor on fds the parent holds open, which is
            // async-signal-safe: no allocation, no lock. The fds stay close-on-exec in the
            // parent, so a concurrent spawn never inherits them.
            unsafe {
                command.pre_exec(move || {
                    for fd in &raw {
                        if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        command
    }
}

/// The daemon's value of each of `names` it has, the environment a confined child starts
/// from; a name the daemon lacks is left out, so it stays unset.
fn inherited(names: &[String]) -> Vec<(String, OsString)> {
    names
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name.clone(), value)))
        .collect()
}

/// The escalation sent to a group whose deadline fired: interrupt, interrupt, terminate,
/// kill, with a [`GRACES`] pause between each, stopping once the group is gone.
const ESCALATION: [Signal; 4] = [
    Signal::SIGINT,
    Signal::SIGINT,
    Signal::SIGTERM,
    Signal::SIGKILL,
];

/// The pause after each escalation signal: 5 s after the polite first SIGINT so a
/// well-behaved process can save and leave, then 1 s each, so 7 s at worst.
const GRACES: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(1),
    Duration::from_secs(1),
];

/// The ladder a timed-out `sh(...)` call's group gets: SIGTERM, then SIGKILL after the
/// grace, stopping once the group is gone.
const TERMINATE: [Signal; 2] = [Signal::SIGTERM, Signal::SIGKILL];

/// How often a grace polls for the group having gone, so escalation stops promptly.
const POLL: Duration = Duration::from_millis(50);

/// Has `command`'s child join the scope `procs` is the open `cgroup.procs` of, by writing `0`
/// to it between `fork` and `exec`. A write the kernel refuses fails the spawn when `required`,
/// and lets the child run in its parent's cgroup when not.
fn join_on_exec(command: &mut Command, procs: OwnedFd, required: bool) {
    let procs = Arc::new(procs);
    // SAFETY: the hook runs in the forked child before it execs, and does one `write(2)` on an
    // fd the parent opened, which is async-signal-safe: no allocation, no lock. The fd is
    // close-on-exec and outlives every attempt.
    unsafe {
        command.pre_exec(move || match nix::unistd::write(&*procs, b"0") {
            Ok(_) => Ok(()),
            Err(_) if !required => Ok(()),
            Err(err) => Err(std::io::Error::from(err)),
        });
    }
}

/// One tracked process group: the run that spawned it and its group id.
struct Group {
    /// Names this registration, so that a ladder never signals a later group given the same
    /// pgid.
    id: u64,
    token: String,
    pgid: Pid,
    /// How many ladders are running on the group; [`ChildProcessGroups::end`] waits them out.
    ladders: usize,
}

/// The child process-group adapter: every live child group, plus the confinement
/// backend and memory ceilings applied at the spawn chokepoint.
pub struct ChildProcessGroups {
    groups: Mutex<Vec<Group>>,
    /// Told each time a ladder leaves a group.
    ladder_done: Condvar,
    /// The id of the next group registered.
    next_group: AtomicU64,
    /// The groups launched detached, by service, for
    /// [`ProcessGroups::keeps_detached_alive`]. afkd never reaps a detached child, so an
    /// entry stays until a probe finds its group gone.
    detached: Mutex<Vec<(String, Pid)>>,
    /// The confinement backend, or `None`. Without one an unsandboxed spawn runs unchanged,
    /// but a spawn whose stack composes to a real policy fails closed rather than run
    /// unconfined.
    confiner: Option<Box<dyn Confiner>>,
    /// The scopes every child is capped in, or why there are none. Fixed at construction, as
    /// the confiner is.
    ceilings: Arc<MemoryCeilings>,
    /// Each live child's scope, by group, ended when it is deregistered.
    leaves: Mutex<Vec<(Pid, OpenLeaf)>>,
}

impl std::fmt::Debug for ChildProcessGroups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildProcessGroups")
            .field("detached", &self.detached)
            .field("ceilings", &self.ceilings)
            .field("leaves", &self.leaves)
            .finish_non_exhaustive()
    }
}

impl ChildProcessGroups {
    /// A fresh adapter with no confiner installed and no scopes.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Self::build(None, MemoryCeilings::undetected())
    }

    /// An adapter whose chokepoint applies `confiner` to every spawn with a real policy.
    #[must_use]
    pub fn with_confiner(confiner: Box<dyn Confiner>) -> Arc<Self> {
        Self::build(Some(confiner), MemoryCeilings::undetected())
    }

    /// An adapter with `confiner`, if any, whose children are capped by `ceilings`: the
    /// daemon's, with the verdict [`crate::cgroup::detect`] reached at start.
    pub fn build(confiner: Option<Box<dyn Confiner>>, ceilings: Arc<MemoryCeilings>) -> Arc<Self> {
        Arc::new(Self {
            groups: Mutex::new(Vec::new()),
            ladder_done: Condvar::new(),
            next_group: AtomicU64::new(0),
            detached: Mutex::new(Vec::new()),
            confiner,
            ceilings,
            leaves: Mutex::new(Vec::new()),
        })
    }

    /// What this chokepoint caps its children with, for `doctor`.
    pub fn ceilings(&self) -> &Arc<MemoryCeilings> {
        &self.ceilings
    }

    /// Whether a confinement backend is installed. The backend is baked in at construction,
    /// so a reload that newly needs confinement this chokepoint lacks is refused.
    pub fn has_confiner(&self) -> bool {
        self.confiner.is_some()
    }

    /// Records that the group `pgid` was launched detached, a process kept alive outside
    /// afkd: by `service`, if any, so a graceful quit stops it last. It is never reaped, so it
    /// keeps its scope: only the scope's holder goes, and the scope lives until the process
    /// exits or afkd's unit stops.
    pub fn mark_detached(&self, service: Option<&str>, pgid: Pid) {
        if let Some(service) = service {
            lock(&self.detached).push((service.to_owned(), pgid));
        }
        if let Some(leaf) = self.take_leaf(pgid) {
            self.ceilings.linger(leaf);
        }
    }

    /// Forgets a group and ends its scope: the child's OOM kill, when its ceiling killed it.
    /// It sends the group no signal. Its callers have already reaped their child (the jail
    /// child, a companion, a plugin clone, the readiness probe and [`Self::output_tracked`]),
    /// so the group's id may by then belong to another group. [`Self::end`] is the one path
    /// with a last kill of the group.
    pub fn deregister(&self, pgid: Pid) -> Option<OomKill> {
        lock(&self.groups).retain(|g| g.pgid != pgid);
        self.end_scope(pgid)
    }

    /// Ends `pgid`'s scope, which kills every process still in it.
    fn end_scope(&self, pgid: Pid) -> Option<OomKill> {
        self.take_leaf(pgid)
            .and_then(|leaf| self.ceilings.leave(&leaf))
    }

    /// Spawns `spec`'s child as [`Self::spawn_in_group`] does, for a caller that reads its
    /// output and ends it with [`Self::end`].
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a spawn that fails, or of a child that cannot be
    /// watched, which is then killed.
    pub fn spawn_piped(
        &self,
        token: &str,
        spec: &SpawnSpec,
        sandbox: &SandboxStack,
    ) -> std::io::Result<PipedChild> {
        let (mut child, pgid) = self.spawn_in_group(token, spec, sandbox)?;
        match piped::watch(pgid, child.stdin.as_ref()) {
            Ok(pidfd) => Ok(PipedChild::new(child, pgid, pidfd)),
            Err(err) => {
                self.kill_registered_now(pgid);
                let _ = child.wait();
                self.deregister(pgid);
                Err(err)
            }
        }
    }

    /// Stops everything `child` left and reaps it, whether or not it has ended: how it ended,
    /// and its OOM kill when its ceiling killed it. A ladder running on its group is waited
    /// out first. The group is killed and forgotten while the child is unreaped, so the id is
    /// still its own; then its scope ends, with whatever left the group.
    pub fn end(&self, child: PipedChild) -> (std::io::Result<ExitStatus>, Option<OomKill>) {
        let pgid = child.pgid();
        let mut groups = lock(&self.groups);
        while groups.iter().any(|g| g.pgid == pgid && g.ladders > 0) {
            groups = self
                .ladder_done
                .wait(groups)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let _ = killpg(pgid, Signal::SIGKILL);
        groups.retain(|g| g.pgid != pgid);
        drop(groups);
        let status = child.reap();
        (status, self.end_scope(pgid))
    }

    /// The files a jail child, and only a jail child, needs to reach read-only at their exact
    /// paths, as the confiner works them out; none without a confiner. For the spawner of a
    /// jail child to pass to [`SpawnSpec::read_only_paths`].
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a confiner that cannot work the images out.
    pub fn jail_images(&self) -> std::io::Result<Vec<PathBuf>> {
        match &self.confiner {
            Some(confiner) => confiner
                .jail_images()
                .map_err(|err| std::io::Error::other(err.to_string())),
            None => Ok(Vec::new()),
        }
    }

    /// Takes `pgid`'s scope out of the record.
    fn take_leaf(&self, pgid: Pid) -> Option<OpenLeaf> {
        let mut leaves = lock(&self.leaves);
        let at = leaves.iter().position(|(owner, _)| *owner == pgid)?;
        Some(leaves.swap_remove(at).1)
    }

    /// How many child groups are tracked, so a test can assert a per-call child leaves the
    /// record as it found it on every path; a count, not a handle.
    #[cfg(any(test, feature = "testutil"))]
    pub fn tracked_groups(&self) -> usize {
        lock(&self.groups).len()
    }

    /// The single process-spawn chokepoint: build the child `Command` from `spec`, confine it
    /// under the composed `sandbox` stack, put it in its own process group, spawn it, and
    /// register it under `token`. Every tracked child is born here, so no spawn site can skip
    /// group tracking or confinement, and a launcher prefix can never strand a caller's
    /// stdio. Callers own reaping and the matching [`ChildProcessGroups::deregister`].
    ///
    /// The spawn and the record happen under one hold of the lock
    /// [`ProcessGroups::kill_all`] takes, so a forced shutdown cannot fall between them and
    /// miss a child. The lock is dropped only across an `ETXTBSY` backoff, when no child
    /// exists.
    ///
    /// An empty stack composes to `None` and spawns exactly as described; a real policy goes
    /// through the backend's [`Confiner::confine`]; with no backend, or a malformed policy,
    /// the spawn fails closed. A policy with a memory or swap ceiling on a chokepoint that
    /// cannot make cgroups fails closed too, before any confinement; without one, an
    /// uncapped chokepoint spawns as it always did.
    ///
    /// A confined child starts with none of the daemon's environment variables but those its
    /// composed sandbox passes on, with the daemon's values; a name the daemon lacks stays
    /// unset. The spec's own variables and the launch plan's are set on top, so what the
    /// config sets for the run always reaches it. An unconfined child inherits the daemon's
    /// whole environment.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a spawn that fails closed, as above, or of a `spawn` that
    /// fails.
    pub fn spawn_in_group(
        &self,
        token: &str,
        spec: &SpawnSpec,
        sandbox: &SandboxStack,
    ) -> std::io::Result<(Child, Pid)> {
        let resolved = spec.composed(sandbox)?;
        let explicit = resolved
            .as_ref()
            .map_or((None, None), |policy| (policy.memory, policy.swap));
        // A jail child holds the default ceiling: the jail's own is enforced on the scopes of
        // the spawns it asks the daemon for, which a request can only lower.
        let jail_child = spec.jail_child;
        let explicit = if jail_child { (None, None) } else { explicit };
        if let Some(refusal) = self.ceilings.refusal(explicit) {
            return Err(std::io::Error::other(refusal));
        }
        let passed = resolved.as_ref().map(|policy| inherited(&policy.env));
        let plan = match resolved {
            None => LaunchPlan::identity(),
            Some(resolved) => match &self.confiner {
                Some(confiner) => if jail_child {
                    confiner.confine_jail_child(&resolved)
                } else {
                    confiner.confine(&resolved)
                }
                .map_err(|err| std::io::Error::other(err.to_string()))?,
                // No backend, but the policy needs confinement: fail closed.
                None => {
                    return Err(std::io::Error::other(
                        "jail confinement required but no backend is installed \
                         on this platform; refusing to spawn unconfined",
                    ))
                }
            },
        };
        let mut command = spec.build(&plan, passed.as_deref());
        command.process_group(0);
        // The scope is made last, so a refused policy leaves none behind; a scope that cannot
        // be made fails the spawn closed.
        let leaf = match &*self.ceilings {
            MemoryCeilings::Capped(scopes) => {
                let (leaf, procs) = scopes.enter(token, explicit)?;
                join_on_exec(&mut command, OwnedFd::from(procs), !jail_child);
                Some(OpenLeaf::Local(leaf))
            }
            MemoryCeilings::Uncapped { .. } => None,
            // The daemon that runs this jail makes the scope. A migration it lets fail fails an
            // explicit ceiling closed, and a child with only the default runs uncapped.
            MemoryCeilings::Remote(remote) => remote
                .enter(token, explicit)
                .map_err(std::io::Error::other)?
                .map(|grant| {
                    join_on_exec(&mut command, grant.procs, explicit != (None, None));
                    OpenLeaf::Remote(grant.number)
                }),
        };
        // Spawn under the groups lock so the child is registered at its birth; on
        // `ETXTBSY` retry, dropping the lock across each backoff so `kill_all` never
        // stalls, which is safe because a failed exec produced no child.
        let mut attempts = 0;
        loop {
            let mut groups = lock(&self.groups);
            match command.spawn() {
                Ok(child) => {
                    let pgid = Pid::from_raw(child.id() as i32);
                    self.record(&mut groups, token, pgid);
                    if let Some(leaf) = leaf {
                        lock(&self.leaves).push((pgid, leaf));
                    }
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
                Err(e) => {
                    if let Some(leaf) = leaf {
                        self.ceilings.leave(&leaf);
                    }
                    return Err(e);
                }
            }
        }
    }

    /// Spawns `spec`'s child tracked, waits for it capturing its output, then deregisters it:
    /// the worktree adapter needs git's stderr. Its own git spawns pass an empty `sandbox`,
    /// since they are afkd's infrastructure, not the confined workload.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a spawn that fails, as [`Self::spawn_in_group`] does, or
    /// of the wait.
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

    /// SIGKILL one group by pgid; a group already gone is ignored. For a caller that knows its
    /// child is unreaped, so the id is still the child's, as the owner of a jail's child does.
    /// Any other uses [`Self::kill_registered_now`].
    pub fn kill_pgid_now(pgid: Pid) {
        let _ = killpg(pgid, Signal::SIGKILL);
    }

    /// SIGKILL the group `pgid` only while it is registered, so that an id already given back
    /// is never signalled. Not token-scoped, because the children of one run share its token
    /// and a token kill would hit another's. For a per-call child that has already answered
    /// and has nothing left to flush, so the escalation ladder would only hold the step.
    pub fn kill_registered_now(&self, pgid: Pid) {
        let groups = lock(&self.groups);
        if groups.iter().any(|g| g.pgid == pgid) {
            let _ = killpg(pgid, Signal::SIGKILL);
        }
    }

    /// Stops the registered group `pgid` the way a timed-out `sh(...)` call's is stopped:
    /// SIGTERM, then SIGKILL after `grace` if it is still there ([`TERMINATE`]).
    pub(crate) fn terminate_registered(&self, pgid: Pid, grace: Duration) {
        let id = lock(&self.groups)
            .iter()
            .find(|g| g.pgid == pgid)
            .map(|g| g.id);
        if let Some(id) = id {
            self.escalate(id, &TERMINATE, &[grace]);
        }
    }

    /// Records the group `pgid` of `token` in `groups`.
    fn record(&self, groups: &mut Vec<Group>, token: &str, pgid: Pid) {
        groups.push(Group {
            id: self.next_group.fetch_add(1, Ordering::Relaxed),
            token: token.to_owned(),
            pgid,
            ladders: 0,
        });
    }

    /// The registrations under `token` or a token derived from it ([`RunToken::covers`]),
    /// collected so no grace is waited out under the lock.
    fn covered(&self, token: &str) -> Vec<u64> {
        lock(&self.groups)
            .iter()
            .filter(|g| RunToken::covers(token, &g.token))
            .map(|g| g.id)
            .collect()
    }

    /// Runs the ladder `signals` on the group registered as `id`, if it still is, counted on
    /// the group for as long as it runs.
    fn escalate(&self, id: u64, signals: &[Signal], graces: &[Duration]) {
        let Some(pgid) = lock(&self.groups).iter_mut().find(|g| g.id == id).map(|g| {
            g.ladders += 1;
            g.pgid
        }) else {
            return;
        };
        let ops = Registered {
            groups: self,
            id,
            pgid,
        };
        run_escalation(&ops, signals, graces);
        if let Some(group) = lock(&self.groups).iter_mut().find(|g| g.id == id) {
            group.ladders -= 1;
        }
        self.ladder_done.notify_all();
    }
}

impl ProcessGroups for ChildProcessGroups {
    /// Stops every group under `token` with the escalating signal sequence: the per-agent
    /// deadline path.
    fn kill_group(&self, token: &str) {
        for id in self.covered(token) {
            self.escalate(id, &ESCALATION, &GRACES);
        }
    }

    /// SIGKILL every group under `token` at once, with no grace in which a killed agent
    /// could finish a side effect: the `Force` path.
    fn kill_group_now(&self, token: &str) {
        let groups = lock(&self.groups);
        for group in groups.iter().filter(|g| RunToken::covers(token, &g.token)) {
            let _ = killpg(group.pgid, Signal::SIGKILL);
        }
    }

    /// SIGTERM, then SIGKILL after `grace`, every group under `token`: a cancelled
    /// `parallel` branch's. One thread per group, so a group ignoring SIGTERM does not delay
    /// the others.
    fn terminate_group(&self, token: &str, grace: Duration) {
        let targets = self.covered(token);
        std::thread::scope(|scope| {
            for id in targets {
                scope.spawn(move || self.escalate(id, &TERMINATE, &[grace]));
            }
        });
    }

    fn kill_all(&self) {
        for group in lock(&self.groups).iter() {
            // Forced shutdown: one SIGKILL to every group; a group already gone is ignored.
            let _ = killpg(group.pgid, Signal::SIGKILL);
        }
    }

    /// Whether a group `service` launched detached is still alive — probed with
    /// signal 0 alone, so `EPERM` reads as alive, and so does a group of zombies. A group
    /// found gone is pruned on the way.
    fn keeps_detached_alive(&self, service: &str) -> bool {
        let mut detached = lock(&self.detached);
        detached.retain(|(_, pgid)| group_present(*pgid));
        detached.iter().any(|(owner, _)| owner == service)
    }
}

/// The three operations the escalation driver needs, behind a seam so its grace policy
/// is testable without real signals or sleeps.
trait EscalationOps {
    /// Whether the group still has a live process ([`group_live`] in production).
    fn present(&self) -> bool;
    /// Sends `signal` to the whole group.
    fn signal(&self, signal: Signal);
    /// Waits up to `grace` for the group to disappear; `true` if it did.
    fn wait_until_gone(&self, grace: Duration) -> bool;
}

/// Escalates one group up the ladder `signals`, the matching grace of `graces` after each
/// but the last, stopping the instant the group is gone.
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
            // Nothing escalates past the final SIGKILL, so there is no gap to wait out.
            None => return,
        }
    }
}

/// The production [`EscalationOps`]: real `killpg` signals to a group for as long as it is
/// registered, and a polled wait.
struct Registered<'a> {
    groups: &'a ChildProcessGroups,
    id: u64,
    pgid: Pid,
}

impl Registered<'_> {
    /// Whether the registration this ladder runs on still stands.
    fn registered(&self, groups: &[Group]) -> bool {
        groups.iter().any(|g| g.id == self.id)
    }
}

impl EscalationOps for Registered<'_> {
    fn present(&self) -> bool {
        self.registered(&lock(&self.groups.groups)) && group_live(self.pgid)
    }

    fn signal(&self, signal: Signal) {
        let groups = lock(&self.groups.groups);
        if self.registered(&groups) {
            let _ = killpg(self.pgid, signal);
        }
    }

    /// Polls up to `grace` for the group to disappear; `true` if it did.
    fn wait_until_gone(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if !self.present() {
                return true;
            }
            std::thread::sleep(POLL);
        }
        !self.present()
    }
}

/// Whether `pgid`'s group still has a live process. A group of zombies only is gone to a
/// ladder: a signal does nothing to it, and an unreaped leader would keep it in being for
/// every grace. Only a leader seen to be a zombie has its group searched for another member.
fn group_live(pgid: Pid) -> bool {
    if !group_present(pgid) {
        return false;
    }
    match ProcStat::read(pgid.as_raw()) {
        Some(leader) if !leader.live => has_live_member(pgid),
        _ => true,
    }
}

/// Whether `/proc` shows a live process in `pgid`'s group; one that cannot be read counts as
/// showing it.
fn has_live_member(pgid: Pid) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    entries.into_iter().any(|entry| {
        let Ok(entry) = entry else {
            return true;
        };
        entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(ProcStat::read)
            .is_some_and(|stat| stat.live && stat.pgrp == pgid.as_raw())
    })
}

/// What a ladder reads of a process from `/proc/<pid>/stat`.
#[derive(Debug, PartialEq, Eq)]
struct ProcStat {
    pgrp: i32,
    /// Whether it still runs: not a zombie, or one whose other threads have not ended.
    live: bool,
}

impl ProcStat {
    /// The process `pid`, or `None` when it is gone or cannot be read.
    fn read(pid: i32) -> Option<Self> {
        Self::parse(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
    }

    /// A `stat` line: `pid (name) state ppid pgrp …`, its twentieth field the thread count.
    /// The name is any bytes, spaces and `)` included, so the fields are read after the last
    /// `)`.
    fn parse(stat: &[u8]) -> Option<Self> {
        let after = &stat[stat.iter().rposition(|&byte| byte == b')')? + 1..];
        let fields: Vec<&str> = std::str::from_utf8(after)
            .ok()?
            .split_ascii_whitespace()
            .collect();
        let dead = matches!(*fields.first()?, "Z" | "X");
        let threads: u32 = fields.get(17)?.parse().ok()?;
        Some(Self {
            pgrp: fields.get(2)?.parse().ok()?,
            live: !dead || threads > 1,
        })
    }
}

/// Whether any process still exists in `pgid`'s group: `ESRCH` means gone, and any other
/// error, such as `EPERM`, means present.
fn group_present(pgid: Pid) -> bool {
    !matches!(killpg(pgid, None::<Signal>), Err(Errno::ESRCH))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefix::{drain_capturing, Capture};
    use afkd_engine::log::{LogSink, LogStream};
    use afkd_engine::sandbox::SandboxPolicy;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, ResolvedPolicy};
    use std::sync::Mutex as StdMutex;
    use std::sync::PoisonError;
    use std::thread;

    impl ChildProcessGroups {
        /// Records a freshly spawned child group under `token`.
        fn register(&self, token: &str, pgid: Pid) {
            self.record(&mut lock(&self.groups), token, pgid);
        }

        /// Builds `spec`'s child in its own process group, registers it under `token`,
        /// waits for it (reaping it), then deregisters it: the spawn → wait → deregister
        /// round the production paths inline.
        fn run_tracked(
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
    }

    /// A single-element stack whose attachment sets `network []` — a non-empty
    /// stack that `compose` reduces to a real `ResolvedPolicy` (`Some`), so the
    /// confined path is exercised. (An *empty* stack composes to `None` ⇒
    /// unconfined.)
    fn sandboxed_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::List(Vec::new())),
                block: None,
            },
        ]))])
    }

    /// A test [`Confiner`] returning a NON-EMPTY launch plan — a fake launcher
    /// script that, when prepended at the chokepoint, `touch`es a marker file and
    /// then execs the original program+args, plus one env addition. Observing the
    /// marker proves the launcher prefix was actually applied to the spawned argv;
    /// recording the composed policy proves `compose` ran and reached the port. This
    /// stands in for the real backend, which returns a real isolation launcher.
    struct MarkingConfiner {
        seen: Arc<StdMutex<Vec<ResolvedPolicy>>>,
        launcher: PathBuf,
    }

    impl Confiner for MarkingConfiner {
        fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(policy.clone());
            Ok(LaunchPlan {
                launcher: vec![self.launcher.to_string_lossy().into_owned()],
                env: vec![("AFKD_PLAN_ENV".into(), "applied".into())],
            })
        }
    }

    /// Writes an executable launcher script that creates `marker` then execs its
    /// arguments — the fake isolation launcher a [`MarkingConfiner`] prepends.
    ///
    /// The write handle is fsync'd and dropped *before* `chmod`, shrinking the
    /// window in which a concurrent fork could inherit a still-open write fd to
    /// the script (the `ETXTBSY` race); the bounded retry in
    /// [`ChildProcessGroups::spawn_in_group`] closes the rest of that window.
    fn write_launcher(dir: &std::path::Path, marker: &std::path::Path) -> PathBuf {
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
    /// prepending its launcher to the program+args and folding its env additions into
    /// the child's environment (ADR-0008 §7, the one place a `Command` is born) —
    /// before placing the child in its group: the launcher runs (its marker appears),
    /// the original program still runs and sees the plan's env, and the **composed**
    /// policy reached the port.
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

        // Under the launcher the program becomes `fake-confiner sh -c …`. The
        // chokepoint absorbs the transient `ETXTBSY` a freshly-written launcher script
        // can hit under parallel load (`SPAWN_ETXTBSY_RETRIES`), so one call launches.
        let spec = SpawnSpec::new("sh")
            .arg("-c")
            .arg(format!(
                "printf %s \"$AFKD_PLAN_ENV\" > '{}'",
                ran.display()
            ))
            .stdio(SpawnStdio::PipedCapture);
        process_groups
            .run_tracked("run-c", &spec, &sandboxed_stack())
            .expect("ran under launcher");

        assert!(marker.exists(), "the launcher prefix was applied and ran");
        assert_eq!(
            std::fs::read_to_string(&ran).unwrap(),
            "applied",
            "the original program ran after the launcher, under the plan's env"
        );
        // `network []` with no fs grant (no structural dirs on this spec).
        let recorded = seen.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!recorded.is_empty(), "the port saw the composed policy");
        assert!(
            recorded.iter().all(|p| p.network.reaches_nothing()),
            "every composed policy reaching the port is `network []`"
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
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(policy.clone());
                Ok(LaunchPlan::identity())
            }
        }
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let process_groups =
            ChildProcessGroups::with_confiner(Box::new(Recording(Arc::clone(&seen))));
        // ADR-0011 §4.3: the run CONTEXT rides down on `SpawnDirs` so the composer can
        // late-bind a deferred `@{run:scratch_dir}` path. It is built from the
        // `RunContext`, not the child env, so an `env { AFKD_SCRATCH_DIR "…" }` binding
        // cannot move the boundary.
        let scratch = "/home/u/.local/state/afkd/runs/build/RUN_ID";
        let spec = SpawnSpec::new("true")
            .current_dir(".")
            .granted_dirs(vec![PathBuf::from(
                "./.afkd/worktrees/wörker/261018-073511",
            )])
            .read_only_carveouts(vec![PathBuf::from(
                "./.afkd/worktrees/wörker/261018-073511/.git/hooks",
            )])
            .read_only_paths(vec![PathBuf::from("./target/debug/afkd")])
            .sandbox_context(BTreeMap::from([(
                "scratch_dir".to_owned(),
                scratch.to_owned(),
            )]))
            .envs([("AFKD_SCRATCH_DIR", "/tmp/bogus-override")])
            .stdio(SpawnStdio::PipedCapture);
        let mut stack = sandboxed_stack();
        stack
            .0
            .push(SandboxPolicy::new(SettingsTree::from_entries(vec![
                SettingsEntry {
                    key: "read_write".into(),
                    line: 2,
                    value: Some(SettingsValue::Scalar("@{run:scratch_dir}".into())),
                    block: None,
                },
            ])));
        process_groups
            .run_tracked("run-r", &spec, &stack)
            .expect("ran confined");

        let cwd = std::env::current_dir().expect("the test's current directory");
        let recorded = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let mut paths: Vec<PathBuf> = recorded[0].fs.iter().map(|(p, _)| p.clone()).collect();
        let mut expected = vec![
            cwd.join(".afkd/worktrees/wörker/261018-073511"),
            cwd.join(".afkd/worktrees/wörker/261018-073511/.git/hooks"),
            cwd.join("target/debug/afkd"),
            PathBuf::from(scratch),
        ];
        // Where the scratch path sorts against the cwd depends on the host.
        paths.sort();
        expected.sort();
        assert_eq!(
            paths, expected,
            "every structural dir is bound at its absolute path, `.` components dropped, \
             and the run path at the context's value"
        );
        // The relative working dir reaches the backend absolute too; no grant reaches it.
        assert_eq!(
            recorded[0].hidden_working_dir.as_deref(),
            Some(cwd.as_path())
        );
    }

    /// A confined child starts with only the daemon's variables its composed sandbox passes
    /// on, with the daemon's values, and the spec's and the launch plan's set on top; an
    /// unconfined one inherits them all. The child is `/usr/bin/env` by path, so the rows
    /// that pass no `PATH` rest on no search path. The daemon's variables here are the ones
    /// cargo sets for the test run, since `readiness`'s tests change this process's `PATH`.
    #[test]
    fn a_confined_spawn_gets_only_the_names_its_sandbox_passes() {
        struct AddingEnv;
        impl Confiner for AddingEnv {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                Ok(LaunchPlan {
                    launcher: Vec::new(),
                    env: vec![("AFKD_PLAN_ENV".into(), "applied".into())],
                })
            }
        }
        // (label, stack, the daemon's variables the child gets beside the config's).
        type Case<'a> = (&'a str, SandboxStack, &'a [(&'a str, &'a str)]);
        let ours = |name: &str| std::env::var(name).expect("cargo sets it for the test run");
        assert_eq!(ours("CARGO_MANIFEST_DIR"), env!("CARGO_MANIFEST_DIR"));
        assert_eq!(ours("CARGO_PKG_VERSION"), env!("CARGO_PKG_VERSION"));
        let unset = "AFKD_TEST_NEVER_SET_ENV_7c1";
        assert_eq!(std::env::var_os(unset), None, "no process sets {unset}");
        let daemon = |name: &str| std::env::var_os(name);
        let level = |env: &[&str]| {
            SandboxPolicy::new(SettingsTree::from_entries(vec![
                SettingsEntry {
                    key: "network".into(),
                    line: 1,
                    value: Some(SettingsValue::List(Vec::new())),
                    block: None,
                },
                SettingsEntry {
                    key: "env".into(),
                    line: 2,
                    value: Some(SettingsValue::List(
                        env.iter().map(|&name| name.to_owned()).collect(),
                    )),
                    block: None,
                },
            ]))
        };
        let spec = SpawnSpec::new("/usr/bin/env")
            .arg("-0")
            .envs([
                ("DEPLOY_REGION", "大阪 — ✓"),
                ("CARGO_PKG_NAME", "the run's own"),
            ])
            .stdio(SpawnStdio::PipedCapture);
        let groups = ChildProcessGroups::with_confiner(Box::new(AddingEnv));
        let child_env = |stack: &SandboxStack| -> BTreeMap<String, String> {
            let out = groups
                .output_tracked("run-env", &spec, stack)
                .expect("env runs");
            assert!(
                out.status.success(),
                "{}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout)
                .expect("UTF-8 variables")
                .split_terminator('\0')
                .map(|pair| {
                    let (name, value) = pair.split_once('=').expect("NAME=value");
                    (name.to_owned(), value.to_owned())
                })
                .collect()
        };
        let config = [
            ("AFKD_PLAN_ENV", "applied"),
            ("CARGO_PKG_NAME", "the run's own"),
            ("DEPLOY_REGION", "大阪 — ✓"),
        ];
        let manifest = ours("CARGO_MANIFEST_DIR");
        let cases: [Case<'_>; 4] = [
            (
                "a sandbox that sets no env passes none of the daemon's",
                sandboxed_stack(),
                &[],
            ),
            (
                "an empty env passes none either",
                SandboxStack(vec![level(&[])]),
                &[],
            ),
            (
                "a listed name passes the daemon's value, an unset one stays unset and the \
                 run's own value wins a clash",
                SandboxStack(vec![level(&[
                    "CARGO_MANIFEST_DIR",
                    "CARGO_PKG_NAME",
                    unset,
                ])]),
                &[("CARGO_MANIFEST_DIR", manifest.as_str())],
            ),
            (
                "a name only the inner of two sandboxes lists is not passed",
                SandboxStack(vec![
                    level(&["CARGO_MANIFEST_DIR"]),
                    level(&["CARGO_MANIFEST_DIR", "CARGO_PKG_VERSION"]),
                ]),
                &[("CARGO_MANIFEST_DIR", manifest.as_str())],
            ),
        ];
        for (label, stack, inherited) in cases {
            let expected: BTreeMap<String, String> = config
                .iter()
                .chain(inherited)
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            let got = child_env(&stack);
            // Names first, so a leak shows which of the daemon's variables leaked and never
            // their values, which may be a credential.
            assert_eq!(
                got.keys().collect::<Vec<_>>(),
                expected.keys().collect::<Vec<_>>(),
                "{label}"
            );
            assert_eq!(got, expected, "{label}");
            // The prediction a caller makes before spawning agrees with what the child got,
            // but for the plan's own variables, which it does not cover.
            let passed = spec.passed_env(&stack).expect("the stack composes");
            assert!(passed.is_some(), "{label}");
            for (name, value) in got.iter().filter(|(name, _)| *name != "AFKD_PLAN_ENV") {
                assert_eq!(
                    spec.child_var(passed.as_deref(), name, daemon),
                    Some(OsString::from(value)),
                    "{label}: {name}"
                );
            }
            assert_eq!(
                spec.child_var(passed.as_deref(), unset, daemon),
                None,
                "{label}"
            );
        }

        // The same spec unconfined: the daemon's variables, the spec's over them, no plan.
        let unconfined = child_env(&SandboxStack::default());
        let passed = spec
            .passed_env(&SandboxStack::default())
            .expect("an empty stack composes");
        assert_eq!(passed, None);
        // `PATH` is left out, since `readiness`'s tests change it under this one.
        for (name, value) in unconfined.iter().filter(|(name, _)| *name != "PATH") {
            assert_eq!(
                spec.child_var(None, name, daemon),
                Some(OsString::from(value)),
                "unconfined: {name}"
            );
        }
        assert_eq!(spec.child_var(None, unset, daemon), None);
        for (name, value) in [
            ("CARGO_MANIFEST_DIR", manifest.as_str()),
            ("CARGO_PKG_VERSION", env!("CARGO_PKG_VERSION")),
            ("CARGO_PKG_NAME", "the run's own"),
            ("DEPLOY_REGION", "大阪 — ✓"),
        ] {
            assert_eq!(
                unconfined.get(name).map(String::as_str),
                Some(value),
                "{name}"
            );
        }
        let names: Vec<_> = unconfined.keys().collect();
        assert!(!unconfined.contains_key("AFKD_PLAN_ENV"), "{names:?}");
        assert!(!unconfined.contains_key(unset), "{names:?}");
    }

    /// An **empty** stack composes to `None` ⇒ unconfined: no launcher is
    /// prepended even with a backend installed, so the program runs exactly as
    /// configured (byte-for-byte the no-sandbox behavior).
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
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty(),
            "the confiner is not consulted for an unsandboxed spawn"
        );
    }

    /// `QuietPipedStderr` gives the child no stdin and no stdout and a stderr pipe the caller
    /// reads: the line the child wrote there comes back whole, wide glyphs and all.
    #[test]
    fn a_quiet_child_with_piped_stderr_hands_its_stderr_to_the_caller() {
        use std::io::Read;
        let groups = ChildProcessGroups::new();
        let spec = SpawnSpec::new("sh")
            .arg("-c")
            .arg("echo out; echo 日本 err >&2")
            .stdio(SpawnStdio::QuietPipedStderr);
        let (mut child, pgid) = groups
            .spawn_in_group("quiet/run", &spec, &SandboxStack::default())
            .expect("spawn the child");
        assert!(child.stdout.is_none(), "stdout is null, not piped");
        assert!(child.stdin.is_none(), "stdin is null, not piped");
        let mut text = String::new();
        child
            .stderr
            .take()
            .expect("stderr is piped")
            .read_to_string(&mut text)
            .expect("read the stderr");
        assert_eq!(text, "日本 err\n");
        child.wait().expect("reap the child");
        groups.deregister(pgid);
    }

    /// A non-empty stack with **no backend installed**, or a backend that rejects the
    /// composed policy, fails the spawn closed (ADR-0011 §5): the chokepoint refuses to
    /// run unconfined, surfacing the reason as an I/O error, rather than silently
    /// dropping or under-honouring the sandbox.
    #[test]
    fn a_confined_spawn_fails_closed() {
        struct Rejecter;
        impl Confiner for Rejecter {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                Err(ConfinementError::new("cannot honor on this platform"))
            }
        }
        let spec = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        for (process_groups, reason) in [
            (ChildProcessGroups::new(), "no backend is installed"),
            (
                ChildProcessGroups::with_confiner(Box::new(Rejecter)),
                "cannot honor",
            ),
        ] {
            let err = process_groups
                .run_tracked("run-n", &spec, &sandboxed_stack())
                .expect_err("a confined spawn must fail closed");
            assert!(err.to_string().contains(reason), "{err}");
        }
    }

    /// A `network []` stack with a second level setting the ceiling `key` to `size`.
    fn ceiling_stack(key: &str, size: &str) -> SandboxStack {
        let mut stack = sandboxed_stack();
        stack
            .0
            .push(SandboxPolicy::new(SettingsTree::from_entries(vec![
                SettingsEntry {
                    key: key.into(),
                    line: 2,
                    value: Some(SettingsValue::Scalar(size.into())),
                    block: None,
                },
            ])));
        stack
    }

    /// A [`Confiner`] whose plan is the identity, counting its calls.
    struct Passing(Arc<StdMutex<usize>>);

    impl Confiner for Passing {
        fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            Ok(LaunchPlan::identity())
        }
    }

    /// The scope source of a chokepoint: the `daemon`'s own, or, for one inside a jail of
    /// ceilings `jail`, the daemon asked for each scope through its [`JailLeaves`].
    ///
    /// [`JailLeaves`]: crate::cgroup::JailLeaves
    fn scope_source(
        daemon: Arc<MemoryCeilings>,
        jail: Option<(Option<u64>, Option<u64>)>,
    ) -> Arc<MemoryCeilings> {
        match jail {
            None => daemon,
            Some(ceiling) => {
                let leaves = crate::cgroup::JailLeaves::new(daemon, ceiling);
                Arc::new(MemoryCeilings::Remote(Arc::new(leaves)))
            }
        }
    }

    /// Under capped scopes every spawn gets a scope of its own, capped at its sandbox's
    /// ceiling or the default, and the child itself joined it before it exec'd: the
    /// `pre_exec` hook wrote `0` to the scope's `cgroup.procs`. A scope whose `memory.events`
    /// counts a kill reports it on deregister, and every scope ends with its child. The same
    /// holds when a jail's chokepoint asks the daemon for each scope, its ceiling lowered to
    /// the jail's.
    #[test]
    fn a_capped_spawn_enters_its_own_scope_and_reports_an_oom() {
        use crate::cgroup::{fake, Ceiling};
        // (the jail's ceilings if the chokepoint is inside one, the hog's scope's memory
        // ceiling, the calm child's)
        for (jail, hog_memory, calm_memory) in [
            // The stack's 64M, and the default for a child that asks for none.
            (None, 64 << 20, 2 << 30),
            // The 64M is lowered to the jail's 32M, which a child that asks for none gets too.
            (Some((Some(32 << 20), None)), 32 << 20, 32 << 20),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let (scopes, runs, steer) = fake::capped(
                dir.path(),
                Ceiling {
                    memory: 2 << 30,
                    swap: 256 << 20,
                },
            )
            .unwrap();
            let groups = ChildProcessGroups::build(
                Some(Box::new(Passing(Arc::default()))),
                scope_source(Arc::new(MemoryCeilings::Capped(scopes)), jail),
            );
            // Two children at once: the hog, which waits to be marked killed, and a calm one.
            let hold = SpawnSpec::new("sh")
                .arg("-c")
                .arg("read -r _ || true")
                .stdio(SpawnStdio::PipedDuplex);
            let (mut hog, hog_pgid) = groups
                .spawn_in_group("hog/run+1", &hold, &ceiling_stack("memory", "64M"))
                .unwrap();
            let (mut calm, calm_pgid) = groups
                .spawn_in_group("calm/run", &hold, &SandboxStack::default())
                .unwrap();
            let (hog_scope, calm_scope) =
                ("afkd-4100-1-hog_run_1.scope", "afkd-4100-2-calm_run.scope");
            let specs = steer.started();
            let ceilings: Vec<_> = specs
                .iter()
                .map(|spec| (spec.name.as_str(), spec.memory, spec.swap))
                .collect();
            assert_eq!(
                ceilings,
                [
                    (hog_scope, hog_memory, 256 << 20),
                    (calm_scope, calm_memory, 256 << 20)
                ],
                "{jail:?}"
            );
            // Written by each child, not by afkd.
            for name in [hog_scope, calm_scope] {
                let procs = std::fs::read_to_string(runs.join(name).join("cgroup.procs")).unwrap();
                assert_eq!(procs, "0", "{jail:?}: {name}");
            }

            std::fs::write(
                runs.join(hog_scope).join("memory.events"),
                "low 0\nhigh 0\nmax 7\noom 1\noom_kill 1\noom_group_kill 1\n",
            )
            .unwrap();
            drop(hog.stdin.take());
            drop(calm.stdin.take());
            hog.wait().unwrap();
            calm.wait().unwrap();
            assert_eq!(
                groups.deregister(hog_pgid),
                Some(OomKill {
                    ceiling: hog_memory
                }),
                "{jail:?}"
            );
            assert_eq!(groups.deregister(calm_pgid), None, "{jail:?}");
            if jail.is_none() {
                assert!(specs.iter().all(|spec| spec.unit == "afkd.service"));
                assert_eq!(steer.ended(), [hog_scope, calm_scope]);
            }
            assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0, "{jail:?}");
            assert!(lock(&groups.leaves).is_empty(), "{jail:?}");
        }
    }

    /// A [`RemoteLeaves`] whose grant's `cgroup.procs` is open read-only, so the child's write
    /// to join it is refused; it records the leaves left.
    #[derive(Debug)]
    struct Unwritable {
        procs: PathBuf,
        left: StdMutex<Vec<u64>>,
    }

    impl afkd_engine::jail::leaf::RemoteLeaves for Unwritable {
        fn enter(
            &self,
            _token: &str,
            _ceiling: (Option<u64>, Option<u64>),
        ) -> Result<Option<afkd_engine::jail::leaf::LeafGrant>, String> {
            let procs = std::fs::File::open(&self.procs).map_err(|err| err.to_string())?;
            Ok(Some(afkd_engine::jail::leaf::LeafGrant {
                number: 7,
                procs: OwnedFd::from(procs),
            }))
        }

        fn left(&self, leaf: u64) -> Result<Option<u64>, String> {
            self.left
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(leaf);
            Ok(None)
        }

        fn released(&self, _leaf: u64) -> Result<(), String> {
            Ok(())
        }
    }

    /// A migration the daemon's leaf refuses fails a spawn with an explicit ceiling closed, and
    /// leaves the leaf given back; a spawn with only the default ceiling runs uncapped.
    #[test]
    fn a_refused_migration_fails_an_explicit_ceiling_closed_and_lets_the_default_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let procs = dir.path().join("cgroup.procs");
        std::fs::write(&procs, "").unwrap();
        let ran = dir.path().join("ran");
        let outer = Arc::new(Unwritable {
            procs,
            left: StdMutex::default(),
        });
        let groups = ChildProcessGroups::build(
            Some(Box::new(Passing(Arc::default()))),
            Arc::new(MemoryCeilings::Remote(Arc::clone(&outer) as _)),
        );
        let spec = SpawnSpec::new("touch")
            .arg(&ran)
            .stdio(SpawnStdio::PipedCapture);

        groups
            .spawn_in_group("run-m", &spec, &ceiling_stack("memory", "64M"))
            .expect_err("an explicit ceiling the leaf cannot join fails closed");
        assert!(!ran.exists(), "the program never ran");
        assert_eq!(groups.tracked_groups(), 0);
        assert_eq!(
            *outer.left.lock().unwrap(),
            [7],
            "the refused leaf was given back"
        );

        groups
            .run_tracked("run-m", &spec, &sandboxed_stack())
            .unwrap();
        assert!(ran.exists(), "a default-capped child runs without the leaf");
        assert_eq!(*outer.left.lock().unwrap(), [7, 7]);
    }

    /// A [`Confiner`] that records which of its two plans each spawn asked for.
    struct Planning(Arc<StdMutex<Vec<&'static str>>>);

    impl Confiner for Planning {
        fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("confine");
            Ok(LaunchPlan::identity())
        }

        fn confine_jail_child(
            &self,
            _policy: &ResolvedPolicy,
        ) -> Result<LaunchPlan, ConfinementError> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("jail child");
            Ok(LaunchPlan::identity())
        }
    }

    /// A descriptor the child inherits is open in it, and closed in a sibling spawned at the same
    /// time, which never asked for it.
    #[test]
    fn an_inherited_fd_is_open_in_its_child_only() {
        use std::io::Read as _;
        let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = OwnedFd::from(ours);
        let number = fd.as_raw_fd();
        let groups = ChildProcessGroups::new();
        let check = format!("test -e /proc/self/fd/{number}");
        let inheriting = SpawnSpec::new("sh")
            .arg("-c")
            .arg(&check)
            .stdio(SpawnStdio::PipedCapture)
            .inherit_fd(fd);
        let sibling = SpawnSpec::new("sh")
            .arg("-c")
            .arg(&check)
            .stdio(SpawnStdio::PipedCapture);
        let stack = SandboxStack::default();
        let (mut with, with_pgid) = groups
            .spawn_in_group("run-fd", &inheriting, &stack)
            .unwrap();
        let (mut without, without_pgid) =
            groups.spawn_in_group("run-fd", &sibling, &stack).unwrap();
        assert!(with.wait().unwrap().success(), "the child holds the fd");
        assert!(!without.wait().unwrap().success(), "its sibling does not");
        groups.deregister(with_pgid);
        groups.deregister(without_pgid);
        // Bound the read below: a descriptor that never closes fails the test, not hangs it.
        theirs
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        // The spec still holds the descriptor, close-on-exec, until it drops.
        // SAFETY: `fcntl(F_GETFD)` only reads the flags of a descriptor number, open or not.
        let flags = unsafe { libc::fcntl(number, libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        drop(inheriting);
        // Read end of file on the peer: it comes only once every copy of the fd is closed, whatever
        // number another thread opens meanwhile.
        let mut buf = [0u8; 1];
        assert_eq!(
            theirs.read(&mut buf).unwrap(),
            0,
            "closed with the spec: its peer reads end of file"
        );
    }

    /// A jail child is planned by [`Confiner::confine_jail_child`], and an ordinary spawn is not.
    /// On a chokepoint that cannot make cgroups the jail's 64M ceiling does not refuse the child,
    /// which holds the default ceiling, while an ordinary spawn under it still is refused.
    #[test]
    fn a_jail_child_is_not_refused_for_the_jails_ceiling_and_plans_as_one() {
        let planned = Arc::new(StdMutex::default());
        let groups = ChildProcessGroups::build(
            Some(Box::new(Planning(Arc::clone(&planned)))),
            MemoryCeilings::undetected(),
        );
        let stack = ceiling_stack("memory", "64M");
        let child = SpawnSpec::new("true")
            .stdio(SpawnStdio::PipedCapture)
            .jail_child();
        assert_eq!(
            child.ceilings(&stack).unwrap(),
            (Some(64 << 20), None),
            "the composed ceiling is still the jail's"
        );
        let (mut jail, pgid) = groups.spawn_in_group("run-j", &child, &stack).unwrap();
        jail.wait().unwrap();
        groups.deregister(pgid);
        assert_eq!(*planned.lock().unwrap(), ["jail child"]);

        let ordinary = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        groups
            .spawn_in_group("run-j", &ordinary, &stack)
            .expect_err("an ordinary spawn under the ceiling is refused");
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// Under capped scopes a jail child's scope is at the default ceiling, whatever the jail's.
    #[test]
    fn a_jail_child_joins_a_scope_at_the_default_ceiling() {
        use crate::cgroup::{fake, Ceiling};
        let dir = tempfile::TempDir::new().unwrap();
        let (scopes, runs, steer) = fake::capped(
            dir.path(),
            Ceiling {
                memory: 2 << 30,
                swap: 256 << 20,
            },
        )
        .unwrap();
        let groups = ChildProcessGroups::build(
            Some(Box::new(Passing(Arc::default()))),
            Arc::new(MemoryCeilings::Capped(scopes)),
        );
        let child = SpawnSpec::new("true")
            .stdio(SpawnStdio::PipedCapture)
            .jail_child();
        let (mut jail, pgid) = groups
            .spawn_in_group("run-j", &child, &ceiling_stack("memory", "64M"))
            .unwrap();
        let [spec] = &steer.started()[..] else {
            panic!("one scope");
        };
        assert_eq!(spec.name, "afkd-4100-1-run-j.scope");
        assert_eq!((spec.memory, spec.swap), (2 << 30, 256 << 20));
        jail.wait().unwrap();
        groups.deregister(pgid);
        assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0);
    }

    /// A [`RemoteLeaves`] that records the ceilings each leaf was asked for and grants none.
    #[derive(Debug, Default)]
    struct Asked(StdMutex<Vec<(Option<u64>, Option<u64>)>>);

    impl afkd_engine::jail::leaf::RemoteLeaves for Asked {
        fn enter(
            &self,
            _token: &str,
            ceiling: (Option<u64>, Option<u64>),
        ) -> Result<Option<afkd_engine::jail::leaf::LeafGrant>, String> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(ceiling);
            Ok(None)
        }

        fn left(&self, _leaf: u64) -> Result<Option<u64>, String> {
            Ok(None)
        }

        fn released(&self, _leaf: u64) -> Result<(), String> {
            Ok(())
        }
    }

    /// Under a remote scope source a jail child's scope is asked for with no ceiling, and an
    /// ordinary spawn's with the stack's.
    #[test]
    fn a_jail_child_asks_the_daemon_for_a_scope_with_no_ceiling() {
        let asked = Arc::new(Asked::default());
        let groups = ChildProcessGroups::build(
            Some(Box::new(Passing(Arc::default()))),
            Arc::new(MemoryCeilings::Remote(Arc::clone(&asked) as _)),
        );
        let stack = ceiling_stack("memory", "64M");
        for spec in [
            SpawnSpec::new("true")
                .stdio(SpawnStdio::PipedCapture)
                .jail_child(),
            SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture),
        ] {
            let (mut child, pgid) = groups.spawn_in_group("run-j", &spec, &stack).unwrap();
            child.wait().unwrap();
            groups.deregister(pgid);
        }
        assert_eq!(
            *asked.0.lock().unwrap(),
            [(None, None), (Some(64 << 20), None)]
        );
    }

    /// The files a jail child is bound are the confiner's, none with no confiner, and a
    /// confiner that cannot tell fails the call.
    #[test]
    fn jail_images_are_the_confiners_and_empty_with_none() {
        struct Images(Result<Vec<PathBuf>, ConfinementError>);

        impl Confiner for Images {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                Ok(LaunchPlan::identity())
            }

            fn jail_images(&self) -> Result<Vec<PathBuf>, ConfinementError> {
                self.0.clone()
            }
        }

        let images = vec![
            PathBuf::from("/opt/afkd/afkd"),
            PathBuf::from("/lib/libc.so.6"),
        ];
        let groups = ChildProcessGroups::with_confiner(Box::new(Images(Ok(images.clone()))));
        assert_eq!(groups.jail_images().unwrap(), images);
        assert_eq!(
            ChildProcessGroups::new().jail_images().unwrap(),
            Vec::<PathBuf>::new()
        );
        let groups = ChildProcessGroups::with_confiner(Box::new(Images(Err(
            ConfinementError::new("no loader"),
        ))));
        assert_eq!(
            groups.jail_images().unwrap_err().to_string(),
            "confinement failed: no loader"
        );
    }

    /// A ceiling the chokepoint cannot enforce refuses the spawn before anything runs,
    /// whichever way it is uncapped and whichever ceiling is set, while a stack with no
    /// ceiling still spawns uncapped, as every spawn did before cgroups.
    #[test]
    fn an_explicit_ceiling_without_cgroups_fails_closed() {
        use crate::cgroup::UncappedCause;
        let dir = tempfile::TempDir::new().unwrap();
        let ran = dir.path().join("ran");
        let spec = SpawnSpec::new("touch")
            .arg(&ran)
            .stdio(SpawnStdio::PipedCapture);
        let host = Arc::new(MemoryCeilings::Uncapped {
            reason: "afkd is not running in a systemd unit (/)".into(),
            cause: UncappedCause::Host,
        });
        for ceilings in [MemoryCeilings::undetected(), host] {
            let confined = Arc::new(StdMutex::new(0));
            let groups = ChildProcessGroups::build(
                Some(Box::new(Passing(Arc::clone(&confined)))),
                Arc::clone(&ceilings),
            );
            let MemoryCeilings::Uncapped { reason, .. } = &*ceilings else {
                unreachable!()
            };
            for stack in [ceiling_stack("memory", "64M"), ceiling_stack("swap", "0")] {
                let err = groups
                    .spawn_in_group("run-m", &spec, &stack)
                    .expect_err("an explicit ceiling must fail closed");
                assert_eq!(
                    err.to_string(),
                    format!(
                        "a jail here sets a memory ceiling, but afkd cannot make cgroups: \
                         {reason}; refusing to spawn uncapped"
                    )
                );
            }
            assert_eq!(groups.tracked_groups(), 0);
            assert_eq!(*confined.lock().unwrap(), 0, "the launcher never ran");
            assert!(!ran.exists());

            // The default ceiling only: spawns, uncapped.
            groups
                .run_tracked("run-m", &spec, &sandboxed_stack())
                .unwrap();
            assert!(ran.exists());
            std::fs::remove_file(&ran).unwrap();
        }
    }

    /// A detached child is never reaped, so only its holder is let go: its scope is released,
    /// not ended, so what the child runs is not killed the moment it is detached, whether the
    /// chokepoint made the scope or a jail's asked the daemon for it. A local one lives on
    /// through every reap after, while a reaped child's scope ends.
    #[test]
    fn a_detached_spawn_keeps_its_scope_and_lets_its_holder_go() {
        use crate::cgroup::{fake, Ceiling};
        // Outside a jail, then inside one with no ceilings of its own.
        for jail in [None, Some((None, None))] {
            let dir = tempfile::TempDir::new().unwrap();
            let (scopes, runs, steer) = fake::capped(
                dir.path(),
                Ceiling {
                    memory: 1 << 30,
                    swap: 0,
                },
            )
            .unwrap();
            let groups = ChildProcessGroups::build(
                None,
                scope_source(Arc::new(MemoryCeilings::Capped(scopes)), jail),
            );
            let spec = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
            let (mut server, pgid) = groups
                .spawn_in_group("web/serve", &spec, &SandboxStack::default())
                .unwrap();
            let server_scope = "afkd-4100-1-web_serve.scope";
            groups.mark_detached(Some("web"), pgid);
            server.wait().unwrap();
            assert!(
                lock(&groups.leaves).is_empty(),
                "{jail:?}: the scope left the record"
            );
            assert_eq!(steer.released(), [server_scope], "{jail:?}");
            assert_eq!(
                steer.ended(),
                Vec::<String>::new(),
                "{jail:?}: a release ends none"
            );
            assert!(
                runs.join(server_scope).exists(),
                "{jail:?}: the detached scope stays"
            );

            if jail.is_none() {
                groups
                    .run_tracked("web/build", &spec, &SandboxStack::default())
                    .unwrap();
                assert_eq!(steer.ended(), ["afkd-4100-2-web_build.scope"]);
                assert!(runs.join(server_scope).exists(), "the detached scope stays");
                assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 1);
            }
        }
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
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        fn graces(&self) -> Vec<Duration> {
            self.graces
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    impl EscalationOps for FakeOps {
        fn present(&self) -> bool {
            // The driver probes `present` before each signal; the fake group is
            // present until a `wait_until_gone` reports it gone (tracked by count).
            match self.gone_after {
                Some(n) => *self.waits.lock().unwrap_or_else(PoisonError::into_inner) < n,
                None => true,
            }
        }

        fn signal(&self, signal: Signal) {
            self.signals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(signal);
        }

        fn wait_until_gone(&self, grace: Duration) -> bool {
            self.graces
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(grace);
            let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
            *waits += 1;
            matches!(self.gone_after, Some(n) if *waits >= n)
        }
    }

    /// Over [`FakeOps`]: the ladder signals in order and stops the instant
    /// the group is gone. A group that never goes drives the full shutdown ladder —
    /// `[SIGINT, SIGINT, SIGTERM, SIGKILL]` over the per-gap `[5s, 1s, 1s]`, summing
    /// to the 7 s worst-case bound with no grace after the final SIGKILL. One already
    /// gone before the first signal is never signalled or waited on (the `present()`
    /// probe at the top of the loop). A timed-out `sh`'s ladder is SIGTERM, its one
    /// grace, then SIGKILL.
    #[test]
    fn the_ladder_stops_where_the_group_goes() {
        use Signal::{SIGINT, SIGKILL, SIGTERM};
        // (the ladder, its graces, the wait on which the group goes, signals sent,
        // graces waited).
        type Case<'a> = (
            &'a [Signal],
            &'a [Duration],
            Option<usize>,
            Vec<Signal>,
            Vec<Duration>,
        );
        let (five, one, ten) = (
            Duration::from_secs(5),
            Duration::from_secs(1),
            Duration::from_secs(10),
        );
        let cases: [Case<'_>; 6] = [
            (
                &ESCALATION,
                &GRACES,
                None,
                vec![SIGINT, SIGINT, SIGTERM, SIGKILL],
                vec![five, one, one],
            ),
            (&ESCALATION, &GRACES, Some(0), vec![], vec![]),
            (&ESCALATION, &GRACES, Some(1), vec![SIGINT], vec![five]),
            // A group that survives both SIGINTs and goes during the SIGTERM grace: SIGKILL is
            // never reached, an early exit at a non-boundary rung.
            (
                &ESCALATION,
                &GRACES,
                Some(3),
                vec![SIGINT, SIGINT, SIGTERM],
                vec![five, one, one],
            ),
            (&TERMINATE, &[ten], None, vec![SIGTERM, SIGKILL], vec![ten]),
            (&TERMINATE, &[ten], Some(1), vec![SIGTERM], vec![ten]),
        ];
        assert_eq!(GRACES.iter().sum::<Duration>(), Duration::from_secs(7));
        for (ladder, graces, gone_after, signals, waited) in cases {
            let ops = FakeOps::new(gone_after);
            run_escalation(&ops, ladder, graces);
            assert_eq!(
                (ops.signals(), ops.graces()),
                (signals, waited),
                "{gone_after:?}"
            );
        }
    }

    /// Spawns a long `sleep` in its own group and verifies [`ProcessGroups::kill_group`]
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
            gone_within(target_pgid, GRACES[0]),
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

    /// Forced shutdown (the second interrupt) must kill the whole spawned
    /// **process tree**, not just the direct child: a child's background grandchildren
    /// die with it. Spawn a shell that backgrounds a grandchild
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
            gone_within(pgid, GRACES[0]),
            "the whole process group/tree must be gone after kill_all"
        );
    }

    /// Whether `pgid`'s group, zombies included, is gone within `limit`.
    fn gone_within(pgid: Pid, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while group_present(pgid) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL);
        }
        true
    }

    /// Whether the process `pid` has ended, reaped or not, within `limit`.
    fn ended_within(pid: Pid, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while ProcStat::read(pid.as_raw()).is_some_and(|stat| stat.live) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL);
        }
        true
    }

    /// `sh -c script` with both outputs piped.
    fn shell(script: &str) -> SpawnSpec {
        SpawnSpec::new("sh")
            .arg("-c")
            .arg(script)
            .stdio(SpawnStdio::PipedCapture)
    }

    /// The pid written to `file`, once it is there.
    fn written_pid(file: &std::path::Path) -> Pid {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            if let Ok(pid) = text.trim().parse() {
                return Pid::from_raw(pid);
            }
            assert!(
                Instant::now() < deadline,
                "no pid written to {}",
                file.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_stat_line_is_read_past_a_name_holding_spaces_and_parentheses() {
        let line = |state: &str, threads: u32| {
            format!("41 (a) Z (ünï) {state} 1 40 40 0 -1 0 0 0 0 0 0 0 0 0 20 0 {threads} 0 9\n")
        };
        for (state, threads, live) in [("S", 1, true), ("Z", 1, false), ("Z", 3, true)] {
            assert_eq!(
                ProcStat::parse(line(state, threads).as_bytes()),
                Some(ProcStat { pgrp: 40, live }),
                "{state} {threads}"
            );
        }
        assert_eq!(ProcStat::parse(b"41 (cut short) S 1"), None);
    }

    /// A ladder on a child that has ended and is not yet reaped returns at once: its group is
    /// the zombie alone, which no grace would see go.
    #[test]
    fn a_ladder_on_an_exited_unreaped_child_returns_at_once() {
        let groups = ChildProcessGroups::new();
        let child = groups
            .spawn_piped("run-z", &shell("exit 0"), &SandboxStack::default())
            .unwrap();
        child.wait_exit().unwrap();
        let started = Instant::now();
        groups.terminate_group("run-z", Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(group_present(child.pgid()), "the zombie is still unreaped");
        assert!(groups.end(child).0.unwrap().success());
    }

    /// A live grandchild in the group of an exited leader still gets the ladder's grace.
    #[test]
    fn a_ladder_gives_a_live_grandchild_its_grace() {
        let groups = ChildProcessGroups::new();
        let child = groups
            .spawn_piped(
                "run-g",
                &shell("trap '' TERM; sleep 30 &"),
                &SandboxStack::default(),
            )
            .unwrap();
        child.wait_exit().unwrap();
        let grace = Duration::from_millis(300);
        let started = Instant::now();
        groups.terminate_group("run-g", grace);
        assert!(started.elapsed() >= grace, "{:?}", started.elapsed());
        let _ = groups.end(child);
    }

    /// A group no longer registered gets no signal, whatever token it was under.
    #[test]
    fn a_deregistered_group_gets_no_signal() {
        let groups = ChildProcessGroups::new();
        let (mut child, pgid) = tracked_sleep(&groups, "run-d");
        groups.deregister(pgid);
        groups.kill_group_now("run-d");
        groups.terminate_group("run-d", Duration::from_secs(5));
        groups.kill_registered_now(pgid);
        assert!(!ended_within(pgid, Duration::from_millis(200)));
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Forgetting a group whose child is reaped signals nothing: its number may by then be a
    /// stranger's, here a live group standing in for the one that took it.
    #[test]
    fn deregister_signals_no_group_that_took_the_reaped_childs_number() {
        let groups = ChildProcessGroups::new();
        let (mut stranger, reused) = tracked_sleep(&groups, "run-r");
        groups.deregister(reused);
        assert!(!ended_within(reused, Duration::from_millis(200)));
        assert_eq!(groups.tracked_groups(), 0);
        let _ = stranger.kill();
        let _ = stranger.wait();
    }

    /// A process in a session of its own that holds the output open does not hold the reader
    /// past [`DRAIN_GRACE`](crate::piped::DRAIN_GRACE), and what was written is all read.
    #[test]
    fn a_pipe_held_from_outside_the_group_ends_within_the_bound() {
        use std::io::Read as _;
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("escaped");
        let script = format!(
            "setsid sh -c 'echo $$ > \"$1\"; exec sleep 30' sh '{0}' &\n\
             while [ ! -s '{0}' ]; do sleep 0.01; done\n\
             i=0; while [ $i -lt 4000 ]; do echo 'línea ✓'; i=$((i+1)); done; printf 'último'",
            file.display()
        );
        let groups = ChildProcessGroups::new();
        let mut child = groups
            .spawn_piped("run-p", &shell(&script), &SandboxStack::default())
            .unwrap();
        let mut out = child.take_stdout().expect("stdout is piped");
        let started = Instant::now();
        let mut text = String::new();
        out.read_to_string(&mut text).unwrap();
        let took = started.elapsed();
        let escaped = written_pid(&file);
        let _ = nix::sys::signal::kill(escaped, Signal::SIGKILL);
        assert!(took >= piped::DRAIN_GRACE, "{took:?}");
        assert!(took < Duration::from_secs(15), "{took:?}");
        assert_eq!(text, "línea ✓\n".repeat(4000) + "último");
        assert!(groups.end(child).0.unwrap().success());
    }

    /// A sink that keeps what it is written, and is stuck on its first line for longer than
    /// [`DRAIN_GRACE`](crate::piped::DRAIN_GRACE), as a paused terminal is.
    #[derive(Default)]
    struct StuckSink(Mutex<Vec<u8>>);

    impl LogSink for StuckSink {
        fn write_line(&self, _: LogStream, line: &[u8]) {
            let mut kept = lock(&self.0);
            if kept.is_empty() {
                thread::sleep(piped::DRAIN_GRACE + Duration::from_millis(500));
            }
            kept.extend_from_slice(line);
        }
    }

    /// What an ended child left in the pipe is all read, however long the reader's sink holds
    /// it up.
    #[test]
    fn a_slow_reader_loses_nothing_an_ended_child_wrote() {
        let script = "i=0; while [ $i -lt 4000 ]; do echo 'línea ✓'; i=$((i+1)); done";
        let groups = ChildProcessGroups::new();
        let mut child = groups
            .spawn_piped("run-s", &shell(script), &SandboxStack::default())
            .unwrap();
        let out = child.take_stdout().expect("stdout is piped");
        // It fits the pipe, so the child ends with all of it unread.
        child.wait_exit().unwrap();
        let sink = StuckSink::default();
        let (lines, _) = drain_capturing(
            std::io::BufReader::new(out),
            Some((&sink, b"")),
            LogStream::Stdout,
            None,
            Capture::Nothing,
        );
        assert_eq!(lines, 4000);
        assert_eq!(*lock(&sink.0), "línea ✓\n".repeat(4000).into_bytes());
        assert!(groups.end(child).0.unwrap().success());
    }

    /// A process in a session of its own that writes without pause does not hold the reader
    /// past [`DRAIN_GRACE`](crate::piped::DRAIN_GRACE).
    #[test]
    fn a_left_writer_that_never_pauses_does_not_hold_the_reader() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("escaped");
        let script = format!(
            "setsid sh -c 'echo $$ > \"$1\"; exec yes' sh '{0}' &\n\
             while [ ! -s '{0}' ]; do sleep 0.01; done",
            file.display()
        );
        let groups = ChildProcessGroups::new();
        let mut child = groups
            .spawn_piped("run-y", &shell(&script), &SandboxStack::default())
            .unwrap();
        let mut out = child.take_stdout().expect("stdout is piped");
        let (done, read) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let _ = done.send(std::io::copy(&mut out, &mut std::io::sink()).is_ok());
        });
        let read = read.recv_timeout(Duration::from_secs(15));
        let _ = nix::sys::signal::kill(written_pid(&file), Signal::SIGKILL);
        reader.join().unwrap();
        assert_eq!(read, Ok(true));
        assert!(groups.end(child).0.unwrap().success());
    }

    /// Ending a child kills what it left in its group, and tells how it ended.
    #[test]
    fn end_kills_what_the_child_left_in_its_group() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("left");
        let script = format!("sleep 30 & echo $! > '{}'; exit 3", file.display());
        let groups = ChildProcessGroups::new();
        let child = groups
            .spawn_piped("run-e", &shell(&script), &SandboxStack::default())
            .unwrap();
        assert_eq!(child.wait_exit().unwrap().code(), Some(3));
        assert_eq!(child.try_exit().unwrap().unwrap().code(), Some(3));
        let left = written_pid(&file);
        let (status, oom) = groups.end(child);
        assert_eq!(status.unwrap().code(), Some(3));
        assert_eq!(oom, None);
        assert!(ended_within(left, Duration::from_secs(5)));
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// Plants an `+x` `exit 0` script and returns it alongside a **writable** handle
    /// held open on it. Linux `execve` returns `ETXTBSY` while any process holds a
    /// write fd to the target, so this deterministically reproduces the
    /// write-then-exec race the chokepoint's retry absorbs — no timing dependence.
    fn busy_script(dir: &std::path::Path) -> (PathBuf, std::fs::File) {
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

    /// The chokepoint retries past a **transient** `ETXTBSY`, and the retry is
    /// **bounded**. Holding a write fd open and releasing it ~50 ms in (well inside the
    /// ~500 ms retry ceiling), the spawn still succeeds — it re-execs through the busy
    /// window rather than failing on the first attempt. Held for the whole call, the
    /// error surfaces once the bound is spent rather than looping forever.
    ///
    /// The 50 ms is a **wall-clock fixture, not an ordering sleep**: the contract is
    /// a retry window that must close *during* the call, so the busy window is the
    /// subject under test. Rendezvousing on an event instead would let the drop land
    /// before the first `execve` and make the test silently vacuous, and there is no
    /// observable "first attempt failed" event to wait on without adding a
    /// production seam. Do not "fix" this into a barrier.
    #[test]
    fn spawn_in_group_retries_a_transient_etxtbsy_and_surfaces_a_persistent_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let (script, busy) = busy_script(dir.path());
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

        let persistent = tempfile::TempDir::new().unwrap();
        let (script, _busy) = busy_script(persistent.path()); // `_busy` held for the call.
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
            "the reaped child is deregistered and a failed exec registers no group",
        );
    }
}
