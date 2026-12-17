//! A jail's body in a process of its own. [`ProcessJail`] is the [`JailHost`] that runs the whole
//! of a `jailed` block, or of a service's slot with a `jail` setting, in a child `afkd jail-eval`
//! process under the composed confinement of the scope, so the kernel confines every std call
//! and not only the `$` lines and agents. The daemon serves the child over a Unix socket with the
//! engine's jail server: what the child cannot do for itself it asks for, and a cgroup leaf it
//! spawns under is made by the daemon.
//!
//! The child is told what it must build its seams from as [`JailSetup`] on its command line: the
//! rendered line prefix, the untagged flag, the worktree repo and namespace and the `bwrap` path.
//! Nothing goes through its environment, which `env.get` reads: it has only the variables its jail
//! lists, its own `TMPDIR` and the channel's descriptor, which `jail-eval` removes at once. Its
//! `TMPDIR` is a short directory in the daemon's own temp dir, not in the run's scratch dir: the
//! tool servers its agents are given are sockets in it, and a socket path holds 107 bytes.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};

use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::eval::{ClosedSeams, Jail, JailHost, Jailed};
use afkd_engine::filesystem::{DirEntry, FileLock, FileStat, FileSystem, TransferError};
use afkd_engine::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use afkd_engine::log::LogSink;
use afkd_engine::sandbox::{SandboxStack, SpawnDirs};
use afkd_engine::sync::{lock, StopToken, STOP_POLL};
use afkd_engine::tools::{ToolHost, ToolListener};
use afkd_engine::worktree::{Worktree, WorktreeError, Worktrees};
use afkd_sandbox::{compose, FsMode, Network, ResolvedPolicy};

use crate::cgroup::JailLeaves;
use crate::command::ShellCommandRunner;
use crate::jailchannel::SocketLink;
use crate::prefix::LinePrefix;
use crate::subprocess::{ChildProcessGroups, Pid, SpawnSpec, SpawnStdio};
use crate::tools::afkd_binary;
use crate::worktree::GitWorktrees;

/// The command a jail's child process is started with: `afkd jail-eval`, then its [`JailSetup`].
pub const JAIL_EVAL: &str = "jail-eval";

/// The variable that tells a jail's child the number of its channel's descriptor.
pub const CHANNEL_VAR: &str = "AFKD_JAIL_CHANNEL";

/// How long a child whose scope has been abandoned has to end before its group is killed.
const ABANDON_GRACE: Duration = Duration::from_secs(5);

/// How long a child whose channel has ended may take to exit on its own before its group is
/// killed, so a child that closes its channel and keeps running never holds the serve.
const EXIT_GRACE: Duration = Duration::from_secs(1);

const PREFIX_FLAG: &str = "--prefix";
const UNTAGGED_FLAG: &str = "--untagged";
const REPO_FLAG: &str = "--repo";
const NAMESPACE_FLAG: &str = "--namespace";
const BWRAP_FLAG: &str = "--bwrap";
const OWN_NETWORK_FLAG: &str = "--own-network";
const OWN_READ_ONLY_FLAG: &str = "--own-read-only";
const OWN_READ_WRITE_FLAG: &str = "--own-read-write";
const OWN_ENV_FLAG: &str = "--own-env";

/// What a jail's child process builds its seams from, which the daemon's runner holds and the
/// child cannot be sent over its channel before it has seams to read it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JailSetup {
    /// The rendered `[name]` prefix its command runner stamps on each output line.
    pub prefix: String,
    /// Whether its command runner writes its child's lines bare.
    pub untagged: bool,
    /// The repository its worktrees are cut in.
    pub repo: PathBuf,
    /// The namespace its worktrees' branches and directories carry, folded, if any.
    pub namespace: Option<String>,
    /// The `bwrap` its own spawns are confined with, if the daemon has one.
    pub bwrap: Option<PathBuf>,
    /// What the jail's own policy grants, its levels composed with no structural dirs, if it
    /// has one: a spawn that grants all of it runs in the jail as it is, with no `bwrap` of its
    /// own (ADR-0086 §2).
    pub own: Option<ResolvedPolicy>,
}

impl JailSetup {
    /// The setup of the runner whose seams are `commands` and `worktrees`, with the `bwrap` the
    /// daemon confines with. The repo is made absolute against the daemon's working directory,
    /// or kept as written when that cannot be told: the jail's child runs with the scope's
    /// working dir as its cwd, not the daemon's, so a relative repo would be resolved a second
    /// time from inside it.
    #[must_use]
    pub fn of(
        commands: &ShellCommandRunner,
        worktrees: &GitWorktrees,
        bwrap: Option<PathBuf>,
    ) -> Self {
        Self {
            prefix: commands.prefix().as_str().to_owned(),
            untagged: commands.untagged(),
            repo: std::path::absolute(worktrees.repo())
                .unwrap_or_else(|_| worktrees.repo().to_path_buf()),
            namespace: worktrees.namespace().map(str::to_owned),
            bwrap,
            own: None,
        }
    }

    /// This setup for a jail whose own policy is `own`.
    #[must_use]
    pub fn with_own(mut self, own: Option<ResolvedPolicy>) -> Self {
        self.own = own;
        self
    }

    /// The prefix as a [`LinePrefix`].
    #[must_use]
    pub fn line_prefix(&self) -> LinePrefix {
        LinePrefix::from_rendered(self.prefix.clone())
    }

    /// The arguments that carry this setup, after [`JAIL_EVAL`].
    #[must_use]
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![PREFIX_FLAG.into(), (&self.prefix).into()];
        if self.untagged {
            args.push(UNTAGGED_FLAG.into());
        }
        args.push(REPO_FLAG.into());
        args.push(self.repo.clone().into());
        if let Some(namespace) = &self.namespace {
            args.push(NAMESPACE_FLAG.into());
            args.push(namespace.into());
        }
        if let Some(bwrap) = &self.bwrap {
            args.push(BWRAP_FLAG.into());
            args.push(bwrap.clone().into());
        }
        if let Some(own) = &self.own {
            args.push(OWN_NETWORK_FLAG.into());
            args.push(own.network.to_env_value().into());
            for (path, mode) in &own.fs {
                args.push(match mode {
                    FsMode::ReadOnly => OWN_READ_ONLY_FLAG.into(),
                    FsMode::ReadWrite => OWN_READ_WRITE_FLAG.into(),
                });
                args.push(path.clone().into());
            }
            for name in &own.env {
                args.push(OWN_ENV_FLAG.into());
                args.push(name.into());
            }
        }
        args
    }

    /// The setup `args` carry, as [`to_args`](Self::to_args) wrote them.
    ///
    /// # Errors
    ///
    /// `Err` names what is wrong: a flag that is not one of the setup's, a flag with no value,
    /// a value that is no text where text is wanted, or the repo missing.
    pub fn from_args(args: &[OsString]) -> Result<Self, String> {
        let mut prefix = String::new();
        let mut untagged = false;
        let mut repo = None;
        let mut namespace = None;
        let mut bwrap = None;
        let mut network = None;
        let mut fs = Vec::new();
        let mut env = Vec::new();
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            let mut value = |flag: &str| {
                args.next()
                    .ok_or_else(|| format!("the jail's setup has {flag} with no value"))
            };
            match flag.to_str() {
                Some(PREFIX_FLAG) => {
                    prefix = text(value(PREFIX_FLAG)?, PREFIX_FLAG)?;
                }
                Some(UNTAGGED_FLAG) => untagged = true,
                Some(REPO_FLAG) => repo = Some(PathBuf::from(value(REPO_FLAG)?)),
                Some(NAMESPACE_FLAG) => {
                    namespace = Some(text(value(NAMESPACE_FLAG)?, NAMESPACE_FLAG)?);
                }
                Some(BWRAP_FLAG) => bwrap = Some(PathBuf::from(value(BWRAP_FLAG)?)),
                Some(OWN_NETWORK_FLAG) => {
                    let written = text(value(OWN_NETWORK_FLAG)?, OWN_NETWORK_FLAG)?;
                    network = Some(Network::from_env_value(&written).map_err(|why| {
                        format!("the jail's setup has {OWN_NETWORK_FLAG} with no network: {why}")
                    })?);
                }
                Some(OWN_READ_ONLY_FLAG) => {
                    fs.push((PathBuf::from(value(OWN_READ_ONLY_FLAG)?), FsMode::ReadOnly));
                }
                Some(OWN_READ_WRITE_FLAG) => {
                    fs.push((
                        PathBuf::from(value(OWN_READ_WRITE_FLAG)?),
                        FsMode::ReadWrite,
                    ));
                }
                Some(OWN_ENV_FLAG) => env.push(text(value(OWN_ENV_FLAG)?, OWN_ENV_FLAG)?),
                _ => {
                    return Err(format!(
                        "the jail's setup has a flag it does not know: {}",
                        flag.to_string_lossy()
                    ))
                }
            }
        }
        Ok(Self {
            prefix,
            untagged,
            repo: repo.ok_or_else(|| format!("the jail's setup has no {REPO_FLAG}"))?,
            namespace,
            bwrap,
            own: own(network, fs, env)?,
        })
    }
}

/// The jail's own policy the setup's `--own-*` flags wrote: `None` with none of them, and an
/// error for a path or variable with no network, which [`JailSetup::to_args`] never writes.
fn own(
    network: Option<Network>,
    fs: Vec<(PathBuf, FsMode)>,
    env: Vec<String>,
) -> Result<Option<ResolvedPolicy>, String> {
    let Some(network) = network else {
        if fs.is_empty() && env.is_empty() {
            return Ok(None);
        }
        return Err(format!(
            "the jail's setup grants paths or variables with no {OWN_NETWORK_FLAG}"
        ));
    };
    Ok(Some(ResolvedPolicy {
        network,
        fs,
        hidden_working_dir: None,
        env,
        memory: None,
        swap: None,
    }))
}

/// `value` as text, or why `flag`'s is not.
fn text(value: &OsStr, flag: &str) -> Result<String, String> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("the jail's setup has {flag} with a value that is not text"))
}

/// What a service runner holds to run its jails in processes: the `bwrap` the children's own
/// spawns are confined with. The program a test starts in place of `afkd` is carried here too.
#[derive(Debug, Clone, Default)]
pub struct ProcessJails {
    bwrap: Option<PathBuf>,
    /// The program and arguments a test starts in place of `afkd jail-eval`: a system-crate unit
    /// test's executable is the test binary.
    #[cfg(test)]
    pub(crate) program: Option<(PathBuf, Vec<OsString>)>,
    /// The abandon grace a test shortens.
    #[cfg(test)]
    pub(crate) grace: Option<Duration>,
    /// Whether a test's hosts are those of a jail inside a jail.
    #[cfg(test)]
    pub(crate) nested: bool,
}

impl ProcessJails {
    /// Jails run in processes whose own spawns are confined with `bwrap`.
    #[must_use]
    pub fn new(bwrap: Option<PathBuf>) -> Self {
        Self {
            bwrap,
            #[cfg(test)]
            program: None,
            #[cfg(test)]
            grace: None,
            #[cfg(test)]
            nested: false,
        }
    }

    /// The host that runs a runner's jails: the runner's `commands` and `worktrees` are what its
    /// children rebuild theirs from, its `process_groups` start them and its output sink is
    /// where the lines of their commands go.
    #[must_use]
    pub fn host(
        &self,
        process_groups: &Arc<ChildProcessGroups>,
        commands: &ShellCommandRunner,
        worktrees: &GitWorktrees,
    ) -> ProcessJail {
        let host = ProcessJail::new(
            Arc::clone(process_groups),
            JailSetup::of(commands, worktrees, self.bwrap.clone()),
            Arc::clone(commands.output_sink()),
        );
        self.overridden(host)
    }

    /// `host`, started in a test with the program and grace the test set.
    #[cfg(test)]
    fn overridden(&self, mut host: ProcessJail) -> ProcessJail {
        host.program.clone_from(&self.program);
        host.nested = self.nested;
        if let Some(grace) = self.grace {
            host.grace = grace;
        }
        host
    }

    /// `host`, as it is outside a test.
    #[cfg(not(test))]
    #[expect(
        clippy::unused_self,
        reason = "the test build's overrides are read off self"
    )]
    fn overridden(&self, host: ProcessJail) -> ProcessJail {
        host
    }
}

/// The [`JailHost`] that runs a jail's whole block in a child `afkd jail-eval` process.
pub struct ProcessJail {
    process_groups: Arc<ChildProcessGroups>,
    setup: JailSetup,
    /// Where the lines of the child's commands go, which are the daemon's runner's.
    output: Arc<dyn LogSink>,
    /// How long an abandoned child has to end.
    grace: Duration,
    /// Where each child's `TMPDIR` is made: the daemon's own temp dir unless this is set.
    tmp_root: Option<PathBuf>,
    /// Whether this is the host of a jail inside a jail, which reads its child's stderr.
    nested: bool,
    /// The program and arguments a test starts in place of `afkd jail-eval`.
    #[cfg(test)]
    program: Option<(PathBuf, Vec<OsString>)>,
}

impl std::fmt::Debug for ProcessJail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessJail")
            .field("process_groups", &self.process_groups)
            .field("setup", &self.setup)
            .field("grace", &self.grace)
            .finish_non_exhaustive()
    }
}

impl ProcessJail {
    /// A host that starts each jail's child through `process_groups`, told `setup`, and writes
    /// the lines of its commands to `output`.
    #[must_use]
    pub fn new(
        process_groups: Arc<ChildProcessGroups>,
        setup: JailSetup,
        output: Arc<dyn LogSink>,
    ) -> Self {
        Self {
            process_groups,
            setup,
            output,
            grace: ABANDON_GRACE,
            tmp_root: None,
            nested: false,
            #[cfg(test)]
            program: None,
        }
    }

    /// This host being the host of a jail inside a jail, whose child is started under a new
    /// `bwrap` that the host may refuse a namespace inside another: it keeps the end of the
    /// child's stderr, still written to the daemon's own, and says why the child ended from it.
    #[must_use]
    pub fn nested(mut self) -> Self {
        self.nested = true;
        self
    }

    /// This host making each child's `TMPDIR` in `root` and not in the daemon's temp dir: the
    /// host of a jail inside a jail makes it in the `TMPDIR` of the jail it is in.
    #[must_use]
    pub fn with_tmp_root(mut self, root: PathBuf) -> Self {
        self.tmp_root = Some(root);
        self
    }

    /// The program and arguments that start a child: `afkd jail-eval` and the setup, told the
    /// jail's own policy, `own`.
    fn command(&self, own: Option<ResolvedPolicy>) -> Result<(PathBuf, Vec<OsString>), String> {
        if let Some(program) = self.program_override() {
            return Ok(program);
        }
        let program = afkd_binary().ok_or("afkd cannot find its own binary")?;
        let mut args = vec![OsString::from(JAIL_EVAL)];
        args.extend(self.setup.clone().with_own(own).to_args());
        Ok((program, args))
    }

    /// What the jail's own policy grants: the levels of the scope of `ctx` composed with no
    /// structural dirs, which every spawn of the child adds its own of.
    fn own(ctx: &RunContext) -> Result<Option<ResolvedPolicy>, String> {
        compose(
            &ctx.sandbox,
            &SpawnDirs::default().with_context(ctx.run_context_map()),
        )
        .map_err(|why| why.to_string())
    }

    /// The memory and swap ceilings, in bytes, the scope of `ctx` composes to, which a child
    /// spawned for it is held to by the leaves it asks for.
    fn ceilings(ctx: &RunContext) -> std::io::Result<(Option<u64>, Option<u64>)> {
        SpawnSpec::new(JAIL_EVAL)
            .current_dir(&ctx.working_dir)
            .granted_dirs(ctx.backing_store.read_write.clone())
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .sandbox_context(ctx.run_context_map())
            .ceilings(&ctx.sandbox)
    }

    /// Runs a jail whose policy this host cannot keep, for `why`, with no child: in the daemon,
    /// over seams that refuse every file, worktree, request and tool server with `why`, and
    /// over the daemon's command runner and workers, whose spawns the chokepoint refuses with
    /// the same words. Nothing the block does reaches the machine unconfined: a call of a remote
    /// daemon is refused too, and what the block reads of the daemon's own process (`env.get`,
    /// the clocks, the host's name) it only reads.
    fn run_refusing(jail: &Jail<'_, '_>, why: String) -> Jailed {
        let refusing = Refusing { why };
        let dialer = Arc::new(Refusing {
            why: refusing.why.clone(),
        });
        jail.run_closed(ClosedSeams {
            fs: &refusing,
            worktrees: &refusing,
            http: &refusing,
            tools: &refusing,
            dialer,
        })
    }

    /// The program a test starts in place of `afkd jail-eval`.
    #[cfg(test)]
    fn program_override(&self) -> Option<(PathBuf, Vec<OsString>)> {
        self.program.clone()
    }

    /// No program replaces `afkd jail-eval` outside a test.
    #[cfg(not(test))]
    #[expect(
        clippy::unused_self,
        reason = "the test build's override is read off self"
    )]
    fn program_override(&self) -> Option<(PathBuf, Vec<OsString>)> {
        None
    }
}

/// The prefix of a child's `TMPDIR`, which is short: the tool servers in it are sockets.
const TMP_PREFIX: &str = "afkd-jail-";

/// A new directory for a child's `TMPDIR` directly inside `root`, or the daemon's temp dir.
fn make_tmp(root: Option<&Path>) -> std::io::Result<tempfile::TempDir> {
    let root = root.map_or_else(std::env::temp_dir, Path::to_path_buf);
    tempfile::Builder::new().prefix(TMP_PREFIX).tempdir_in(root)
}

/// The tool host of a jail whose child opens its own tool servers: it holds a directory that is
/// directly inside the child's `TMPDIR`, where the child makes them, and opens none itself.
struct JailTools {
    tmp: PathBuf,
}

impl ToolHost for JailTools {
    fn open(&self) -> Result<Box<dyn ToolListener>, String> {
        Err("a jail's tool servers are opened in the jail".to_owned())
    }

    fn holds(&self, dir: &Path) -> bool {
        dir.file_name().is_some() && dir.parent() == Some(self.tmp.as_path())
    }
}

/// The seams of a jail whose policy cannot be kept here, which refuse everything with `why`: a
/// block that cannot run confined runs over them, so what reaches the machine is only what the
/// daemon's command runner and workers spawn, and the chokepoint refuses those with the same
/// words.
struct Refusing {
    why: String,
}

impl Refusing {
    fn error(&self) -> std::io::Error {
        std::io::Error::other(self.why.clone())
    }
}

impl FileSystem for Refusing {
    fn exists(&self, _: &Path) -> bool {
        false
    }
    fn is_dir(&self, _: &Path) -> bool {
        false
    }
    fn is_file(&self, _: &Path) -> bool {
        false
    }
    fn delete(&self, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn remove_dir(&self, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn remove_dir_all(&self, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn read(&self, _: &Path) -> std::io::Result<String> {
        Err(self.error())
    }
    fn open(&self, _: &Path) -> std::io::Result<Box<dyn Read>> {
        Err(self.error())
    }
    fn write(&self, _: &Path, _: &str) -> std::io::Result<()> {
        Err(self.error())
    }
    fn create_dir(&self, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn link_skill(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn read_dir(&self, _: &Path) -> std::io::Result<Vec<DirEntry>> {
        Err(self.error())
    }
    fn stat(&self, _: &Path) -> std::io::Result<FileStat> {
        Err(self.error())
    }
    fn copy_path(&self, _: &Path, _: &Path) -> Result<(), TransferError> {
        Err(TransferError::From(self.error()))
    }
    fn move_path(&self, _: &Path, _: &Path) -> Result<(), TransferError> {
        Err(TransferError::From(self.error()))
    }
    fn append(&self, _: &Path, _: &str) -> std::io::Result<()> {
        Err(self.error())
    }
    fn symlink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        Err(self.error())
    }
    fn try_lock(&self, _: &Path) -> std::io::Result<Option<FileLock>> {
        Err(self.error())
    }
}

impl Worktrees for Refusing {
    fn create(
        &self,
        from: &str,
        _: Option<&Path>,
        _: &RunToken,
        _: &[Worktree],
    ) -> Result<Worktree, WorktreeError> {
        Err(WorktreeError::new(from, self.why.clone()))
    }

    fn teardown(&self, _: Worktree) -> Result<(), String> {
        Ok(())
    }
}

impl HttpClient for Refusing {
    fn send(&self, _: &HttpRequest, _: &SandboxStack) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Failed(self.why.clone()))
    }
}

impl ToolHost for Refusing {
    fn open(&self) -> Result<Box<dyn ToolListener>, String> {
        Err(self.why.clone())
    }
}

impl DaemonDialer for Refusing {
    fn call(&self, _: DaemonTarget<'_>, request: &DaemonRequest, _: &StopToken) -> DaemonReply {
        Err(format!("{}: {}", request.call_name(), self.why))
    }

    fn quit_local(&self) -> Result<(), String> {
        Err(self.why.clone())
    }

    fn reload_local(&self) -> Result<(), String> {
        Err(self.why.clone())
    }
}

/// What a jail inside a jail's failure to start says when `bwrap` was refused a namespace inside
/// another: what is wrong and what refuses it, with no double quote, so the JSON trace keeps it
/// verbatim. `bwrap`'s own line follows it.
pub(crate) const NESTING_REFUSED: &str =
    "the host refuses a namespace inside another, so a jail inside a \
     jail cannot start here unless it grants all its outer jail does; on Ubuntu, \
     kernel.apparmor_restrict_unprivileged_userns and the bwrap-userns-restrict profile refuse it";

/// The parts of `bwrap`'s lines that say the kernel or the host refused it a namespace: its old
/// and new wordings of the permission refusal, the failed `clone` and the uid map it could not
/// write.
const NESTING_REFUSALS: [&str; 3] = [
    "No permissions to creat",
    "Creating new namespace failed",
    "setting up uid map",
];

/// The last line of `stderr` that is `bwrap` saying it was refused a namespace, trimmed.
fn nesting_refusal(stderr: &str) -> Option<&str> {
    stderr.lines().map(str::trim).rev().find(|line| {
        line.starts_with("bwrap: ")
            && NESTING_REFUSALS
                .iter()
                .any(|refusal| line.contains(refusal))
    })
}

/// Why a jail's child ended, as the serve fails with it: when the end of `stderr`, if it was
/// kept, holds `bwrap`'s refusal of a namespace, [`NESTING_REFUSED`] and that line; otherwise the
/// child's `status`.
fn ended_why(status: &str, stderr: Option<&str>) -> String {
    match stderr.and_then(nesting_refusal) {
        Some(line) => format!("{NESTING_REFUSED}: {line}"),
        None => format!("the jail's process ended: {status}"),
    }
}

/// How many bytes of the end of a child's stderr are kept.
const TAIL_BYTES: usize = 8 * 1024;

/// The end of a jail child's stderr, which a detached thread forwards to the daemon's own stderr
/// as it arrives and keeps the last [`TAIL_BYTES`] of, so a jail that fails to start has `bwrap`'s
/// line to say why.
struct StderrTail {
    state: Mutex<TailState>,
    /// Told when the stream has ended.
    ended: Condvar,
}

/// What the thread has read: the last bytes, and whether the stream has ended.
struct TailState {
    tail: Vec<u8>,
    done: bool,
}

impl StderrTail {
    /// Forwards `stderr` to this process's own stderr and keeps its tail, from a thread that
    /// ends at the end of the stream or a read error. The thread is never joined: a descendant
    /// that holds the pipe open holds the thread and never the serve.
    fn drain(stderr: ChildStderr) -> Arc<Self> {
        let kept = Arc::new(Self {
            state: Mutex::new(TailState {
                tail: Vec::new(),
                done: false,
            }),
            ended: Condvar::new(),
        });
        let reading = Arc::clone(&kept);
        let started = std::thread::Builder::new()
            .name("jail-stderr".to_owned())
            .spawn(move || reading.read_all(stderr));
        if started.is_err() {
            kept.finish();
        }
        kept
    }

    /// Reads `stderr` to its end, forwarding and keeping each chunk, then marks the tail done.
    fn read_all(&self, mut stderr: ChildStderr) {
        let mut chunk = [0_u8; 4096];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    // The daemon's log may be closed or full: the tail is kept all the same.
                    let _ = std::io::stderr().write_all(&chunk[..read]);
                    let mut state = lock(&self.state);
                    state.tail.extend_from_slice(&chunk[..read]);
                    let over = state.tail.len().saturating_sub(TAIL_BYTES);
                    state.tail.drain(..over);
                }
                Err(why) if why.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        self.finish();
    }

    /// Marks the stream ended.
    fn finish(&self) {
        lock(&self.state).done = true;
        self.ended.notify_all();
    }

    /// The tail as text, once the stream has ended or `wait` has passed.
    fn text(&self, wait: Duration) -> String {
        let (state, _) = self
            .ended
            .wait_timeout_while(lock(&self.state), wait, |state| !state.done)
            .unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&state.tail).into_owned()
    }
}

/// The child of a jail, and the one place it is reaped: the serve asks why it ended, the watcher
/// kills it, and the guard that owns it ends it, each from a thread of its own.
struct JailChild {
    /// The child's group, which it leads: its pid.
    pgid: Pid,
    state: Mutex<ChildState>,
    /// The end of the child's stderr, when the host of a jail inside a jail keeps it.
    stderr: Option<Arc<StderrTail>>,
}

/// The child, and how it ended once it has been reaped.
struct ChildState {
    child: Child,
    status: Option<ExitStatus>,
}

impl JailChild {
    fn new(child: Child, pgid: Pid, stderr: Option<Arc<StderrTail>>) -> Self {
        Self {
            pgid,
            state: Mutex::new(ChildState {
                child,
                status: None,
            }),
            stderr,
        }
    }

    /// Ends the child and gives its status: the child has `grace` to exit on its own, then its
    /// group is killed, which takes any process it left, and the child is reaped. The status is
    /// kept, so every later call gives it at once. `None` if the child cannot be reaped.
    fn end(&self, grace: Duration) -> Option<ExitStatus> {
        if let Some(status) = lock(&self.state).status {
            return Some(status);
        }
        // Looking without reaping: the leader's zombie keeps the group's id reserved, so the
        // kill below can never reach a group that is not this child's.
        let deadline = Instant::now() + grace;
        while let Ok(WaitStatus::StillAlive) = waitid(
            Id::Pid(self.pgid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        ) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(STOP_POLL));
        }
        let mut state = lock(&self.state);
        if state.status.is_none() {
            ChildProcessGroups::kill_pgid_now(self.pgid);
            state.status = state.child.wait().ok();
        }
        state.status
    }

    /// Kills the child's group, unless the child has been reaped, when its id may be another's.
    fn kill(&self) {
        if lock(&self.state).status.is_none() {
            ChildProcessGroups::kill_pgid_now(self.pgid);
        }
    }

    /// Why the child ended, once it has: its status as Rust shows it, or `bwrap`'s refusal of a
    /// namespace when the child's stderr was kept and holds it. Waits up to `grace` for a child
    /// that has not exited, and up to `grace` for its stderr to end.
    fn why_ended(&self, grace: Duration) -> String {
        let status = self
            .end(grace)
            .map_or_else(|| "its status is not known".to_owned(), |s| s.to_string());
        let stderr = self.stderr.as_ref().map(|tail| tail.text(grace));
        ended_why(&status, stderr.as_deref())
    }
}

/// The child of a jail, which is killed, reaped and deregistered when this drops, a panic
/// included.
struct ChildGuard<'a> {
    process_groups: &'a ChildProcessGroups,
    child: Arc<JailChild>,
    /// Dropped last, which tells the watcher that the child has ended.
    _ended: Sender<()>,
}

impl Drop for ChildGuard<'_> {
    fn drop(&mut self) {
        self.child.end(Duration::ZERO);
        self.process_groups.deregister(self.child.pgid);
    }
}

/// Kills the child's group once `stop` is cancelled and `ended` has not told that the child ended
/// within `grace`. Returns when the child has ended.
fn watch(stop: &StopToken, child: &JailChild, grace: Duration, ended: &Receiver<()>) {
    loop {
        if let Err(RecvTimeoutError::Disconnected) = ended.recv_timeout(STOP_POLL) {
            return;
        }
        if stop.is_cancelled() {
            if let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(grace) {
                child.kill();
            }
            return;
        }
    }
}

impl JailHost for ProcessJail {
    /// Starts the child and serves it, in the order a jail fails closed: nothing runs of the block
    /// unless the child started, and the child never outlives the call.
    fn run(&self, jail: &Jail<'_, '_>) -> Jailed {
        let ctx = jail.context();
        let cannot = |why: &dyn std::fmt::Display| {
            jail.cannot_start(format!("the jail cannot be started: {why}"))
        };
        // First of all, before any socket, directory or process: a jail whose memory or swap
        // ceiling this host cannot hold its children to starts no child, since no child of it
        // could be started without its ceiling.
        let ceilings = match Self::ceilings(ctx) {
            Ok(ceilings) => ceilings,
            Err(why) => return cannot(&why),
        };
        if let Some(why) = self.process_groups.ceilings().refusal(ceilings) {
            return Self::run_refusing(jail, why);
        }
        let (ours, theirs) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(why) => return cannot(&why),
        };
        let tmp = match make_tmp(self.tmp_root.as_deref()) {
            Ok(tmp) => tmp,
            Err(why) => return cannot(&why),
        };
        let tmp_dir = match std::path::absolute(tmp.path()) {
            Ok(dir) => dir,
            Err(why) => return cannot(&why),
        };
        let own = match Self::own(ctx) {
            Ok(own) => own,
            Err(why) => return cannot(&why),
        };
        let (program, args) = match self.command(own) {
            Ok(command) => command,
            Err(why) => return cannot(&why),
        };
        let images = match self.process_groups.jail_images() {
            Ok(images) => images,
            Err(why) => return cannot(&why),
        };
        let theirs = OwnedFd::from(theirs);
        let mut granted = ctx.backing_store.read_write.clone();
        granted.push(tmp_dir.clone());
        let spec = SpawnSpec::new(program)
            .args(args)
            .current_dir(&ctx.working_dir)
            .granted_dirs(granted)
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .read_only_paths(images)
            .sandbox_context(ctx.run_context_map())
            .envs([
                ("TMPDIR".to_owned(), tmp_dir.to_string_lossy().into_owned()),
                (CHANNEL_VAR.to_owned(), theirs.as_raw_fd().to_string()),
            ])
            .stdio(if self.nested {
                SpawnStdio::QuietPipedStderr
            } else {
                SpawnStdio::Quiet
            })
            .inherit_fd(theirs)
            .jail_child();
        let leaves = JailLeaves::new(Arc::clone(self.process_groups.ceilings()), ceilings);
        let link = SocketLink::new(ours);
        let tools = JailTools { tmp: tmp_dir };
        let token = ctx.run_token.as_str();
        let (mut child, pgid) = match self
            .process_groups
            .spawn_in_group(token, &spec, &ctx.sandbox)
        {
            Ok(spawned) => spawned,
            Err(why) => return cannot(&why),
        };
        let stderr = child.stderr.take().map(StderrTail::drain);
        // The child has its own copy of the descriptor now.
        drop(spec);

        std::thread::scope(|scope| {
            let (ended, ending) = mpsc::channel();
            let child = Arc::new(JailChild::new(child, pgid, stderr));
            // Before anything that can panic: the guard ends the child on every way out.
            let _child = ChildGuard {
                process_groups: &self.process_groups,
                child: Arc::clone(&child),
                _ended: ended,
            };
            let watched = Arc::clone(&child);
            scope.spawn(move || watch(&ctx.stop, &watched, self.grace, &ending));
            let why_ended = || child.why_ended(EXIT_GRACE);
            jail.serve_child(&link, &leaves, &*self.output, &tools, &why_ended)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> JailSetup {
        JailSetup {
            prefix: "[日本]    ".to_owned(),
            untagged: true,
            repo: PathBuf::from("/work/my repo/日本"),
            namespace: None,
            bwrap: Some(PathBuf::from("/usr/bin/bwrap")),
            own: None,
        }
    }

    /// A jail's own policy over `network`, read-only `/usr/`, read-write `rw` and two variables.
    fn own_policy(network: &str, rw: &str) -> ResolvedPolicy {
        ResolvedPolicy {
            network: Network::from_env_value(network).unwrap(),
            fs: vec![
                (PathBuf::from(rw), FsMode::ReadWrite),
                (PathBuf::from("/usr/"), FsMode::ReadOnly),
            ],
            hidden_working_dir: None,
            env: vec!["HOME".to_owned(), "LANG".to_owned()],
            memory: None,
            swap: None,
        }
    }

    const REFUSAL: &str = "bwrap: No permissions to create a new namespace";

    #[test]
    fn a_namespace_refusal_in_the_tail_is_explained_with_bwraps_own_line() {
        let long = "bwrap: No permissions to create new namespace, likely because the kernel \
                    does not allow non-privileged user namespaces. On e.g. debian this can be \
                    enabled with 'sysctl kernel.unprivileged_userns_clone=1'.";
        let old = "bwrap: No permissions to creating new namespace, likely because the kernel \
                   does not allow non-privileged user namespaces.";
        let failed = "bwrap: Creating new namespace failed: Operation not permitted";
        let uid = "bwrap: setting up uid map: Permission denied";
        for line in [REFUSAL, long, old, failed, uid] {
            assert_eq!(
                ended_why("exit status: 1", Some(&format!("{line}\n"))),
                format!("{NESTING_REFUSED}: {line}"),
                "{line}"
            );
        }
        assert!(!NESTING_REFUSED.contains('"'));
        // Among other output, and bytes that are no text, which read lossy.
        let mixed = String::from_utf8_lossy(
            b"afkd jail-eval: starting\n  bwrap: No permissions to create a new namespace  \n\xff\xfe\n",
        )
        .into_owned();
        assert_eq!(
            ended_why("exit status: 1", Some(&mixed)),
            format!("{NESTING_REFUSED}: {REFUSAL}")
        );
        // The last of two refusals is the one said.
        let twice = format!("{REFUSAL}\n{failed}\n");
        assert_eq!(nesting_refusal(&twice), Some(failed));
    }

    #[test]
    fn anything_else_in_the_tail_leaves_the_status_as_the_why() {
        let plain = "the jail's process ended: exit status: 1";
        for stderr in [
            Some("afkd jail-eval: the channel is closed\n"),
            Some("bwrap: execvp afkd: No such file or directory\n"),
            // Not bwrap's own line.
            Some("note: No permissions to create a new namespace\n"),
            Some(""),
            None,
        ] {
            assert_eq!(ended_why("exit status: 1", stderr), plain, "{stderr:?}");
        }
        assert_eq!(nesting_refusal(""), None);
    }

    /// A [`StderrTail`] over a pipe, with the pipe's write end.
    fn tail_on_a_pipe() -> (Arc<StderrTail>, std::io::PipeWriter) {
        let (reader, writer) = std::io::pipe().unwrap();
        (
            StderrTail::drain(ChildStderr::from(OwnedFd::from(reader))),
            writer,
        )
    }

    #[test]
    fn a_tail_keeps_the_last_bytes_and_is_done_when_the_writer_closes() {
        let (tail, mut writer) = tail_on_a_pipe();
        let mut written = vec![b'a'; TAIL_BYTES + 100];
        written.extend_from_slice("日本 end".as_bytes());
        writer.write_all(&written).unwrap();
        drop(writer);
        let started = Instant::now();
        let text = tail.text(Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(text.len(), TAIL_BYTES);
        assert!(text.ends_with("日本 end"), "{}", &text[text.len() - 20..]);
        assert!(text.starts_with('a'));
    }

    #[test]
    fn a_tail_does_not_wait_past_its_bound_for_a_writer_that_holds_the_pipe() {
        let (tail, mut writer) = tail_on_a_pipe();
        writer.write_all(b"held open\n").unwrap();
        // Let the thread read it, then ask while the writer is still open.
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        let text = tail.text(Duration::from_millis(200));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(150), "{waited:?}");
        assert!(waited < Duration::from_secs(10), "{waited:?}");
        assert_eq!(text, "held open\n");
        drop(writer);
    }

    #[test]
    fn a_setup_round_trips_through_its_arguments() {
        let wide = JailSetup {
            prefix: "[tg]      ".to_owned(),
            ..setup()
        };
        for original in [
            setup(),
            wide,
            JailSetup {
                prefix: String::new(),
                untagged: false,
                namespace: Some("selfdev.develop".to_owned()),
                bwrap: None,
                ..setup()
            },
            JailSetup {
                prefix: "[a] ]b[ ".to_owned(),
                ..setup()
            },
            setup().with_own(Some(own_policy(
                "--list a.example:443 localhost:* --list a.example:443",
                "/work/my repo/日本/",
            ))),
            // A jail whose network reaches nothing, and a path that starts like a flag.
            setup().with_own(Some(own_policy("", "--own-env/"))),
        ] {
            let args = original.to_args();
            assert_eq!(JailSetup::from_args(&args).unwrap(), original, "{args:?}");
        }
    }

    #[test]
    fn a_setup_names_a_relative_repo_by_its_absolute_path() {
        let groups = ChildProcessGroups::new();
        let commands = ShellCommandRunner::new(Arc::clone(&groups), LinePrefix::plain("svc"));
        let worktrees = GitWorktrees::new(".", groups);
        let repo = std::env::current_dir().unwrap();
        let setup = JailSetup::of(&commands, &worktrees, None);
        assert_eq!(setup.repo, repo);
        let args = setup.to_args();
        let at = args.iter().position(|arg| arg == REPO_FLAG).unwrap();
        assert_eq!(args[at + 1], repo.as_os_str());
    }

    #[test]
    fn a_setup_refuses_an_own_path_or_variable_with_no_network() {
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        for words in [
            ["--repo", "/r", "--own-read-only", "/usr/"],
            ["--repo", "/r", "--own-env", "HOME"],
        ] {
            let why = JailSetup::from_args(&args(&words)).unwrap_err();
            assert!(why.contains("--own-network"), "{why}");
        }
        let unreadable = args(&["--repo", "/r", "--own-network", "--list a.example"]);
        assert!(JailSetup::from_args(&unreadable).is_err());
    }

    #[test]
    fn a_prefix_with_padding_brackets_and_wide_characters_is_one_argument() {
        let args = setup().to_args();
        assert_eq!(args[0], PREFIX_FLAG);
        assert_eq!(args[1], "[日本]    ");
        assert_eq!(
            JailSetup::from_args(&args).unwrap().line_prefix().as_str(),
            "[日本]    "
        );
    }

    #[test]
    fn a_setup_refuses_a_missing_repo_a_missing_value_and_a_flag_it_does_not_know() {
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            JailSetup::from_args(&args(&["--prefix", "[x] "])).unwrap_err(),
            "the jail's setup has no --repo"
        );
        assert_eq!(
            JailSetup::from_args(&args(&["--repo"])).unwrap_err(),
            "the jail's setup has --repo with no value"
        );
        assert_eq!(
            JailSetup::from_args(&args(&["--repo", "/r", "--frobnicate"])).unwrap_err(),
            "the jail's setup has a flag it does not know: --frobnicate"
        );
        assert_eq!(
            JailSetup::from_args(&args(&["/r"])).unwrap_err(),
            "the jail's setup has a flag it does not know: /r"
        );
    }

    #[test]
    fn a_childs_tmpdir_is_short_and_holds_a_tool_servers_socket_wherever_the_scratch_dir_is() {
        // The socket of a tool server: `<tmpdir>/afkd-tools-XXXXXX/s`.
        let tools = "/afkd-tools-XXXXXX/s".len();
        let made = make_tmp(Some(Path::new("/tmp"))).unwrap();
        assert_eq!(made.path().parent(), Some(Path::new("/tmp")));
        assert!(made.path().as_os_str().len() + tools <= 107, "{made:?}");
        // The scratch dir does not enter into it: the dir is made in the daemon's temp dir.
        let by_default = make_tmp(None).unwrap();
        assert_eq!(
            by_default.path().parent(),
            Some(std::env::temp_dir().as_path())
        );
        let name = by_default.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(TMP_PREFIX), "{name}");
        assert_eq!(name.len(), TMP_PREFIX.len() + 6);
    }

    #[test]
    fn a_tool_host_holds_only_a_directory_directly_inside_the_tmpdir() {
        let tools = JailTools {
            tmp: PathBuf::from("/tmp/afkd-jail-x"),
        };
        assert!(tools.holds(Path::new("/tmp/afkd-jail-x/tools-1")));
        assert!(!tools.holds(Path::new("/tmp/afkd-jail-x")));
        assert!(!tools.holds(Path::new("/tmp/afkd-jail-x/tools-1/deeper")));
        assert!(!tools.holds(Path::new("/tmp/afkd-jail-x/..")));
        assert!(!tools.holds(Path::new("/tmp/other/tools-1")));
        assert!(tools.open().is_err());
    }

    /// The seams a jail that cannot be held to its ceiling runs over answer with its words and
    /// do nothing.
    #[test]
    fn the_seams_of_a_jail_that_cannot_be_held_refuse_with_its_words() {
        let refusing = Refusing {
            why: "refused: 日本".to_owned(),
        };
        let path = Path::new("/work/x");
        assert!(!refusing.exists(path) && !refusing.is_dir(path) && !refusing.is_file(path));
        let write = refusing.write(path, "x").unwrap_err();
        assert_eq!(write.to_string(), refusing.why);
        let read = refusing.read(path).unwrap_err();
        assert_eq!(read.to_string(), refusing.why);
        assert!(refusing.try_lock(path).is_err());
        let made = refusing
            .create("main", None, &RunToken::new("t"), &[])
            .unwrap_err();
        assert_eq!(made.reason, refusing.why);
        assert_eq!(ToolHost::open(&refusing).err(), Some(refusing.why.clone()));
        let request = HttpRequest {
            method: "GET".to_owned(),
            url: "http://example.test/".to_owned(),
            headers: Vec::new(),
            body: None,
            timeout: Duration::from_secs(1),
        };
        let sent = refusing.send(&request, &SandboxStack::default());
        assert_eq!(sent.unwrap_err(), HttpError::Failed(refusing.why.clone()));
        // A call of a remote daemon is not dialled from the daemon either.
        let dialed = refusing.call(
            DaemonTarget::Remote {
                addr: "example.test:1",
                password: None,
            },
            &DaemonRequest::GetCapacity("heavy".to_owned()),
            &StopToken::new(),
        );
        assert_eq!(
            dialed.unwrap_err(),
            format!("afkd.get_capacity: {}", refusing.why)
        );
        assert_eq!(refusing.quit_local().unwrap_err(), refusing.why);
    }
}
