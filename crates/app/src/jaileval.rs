//! `afkd jail-eval`, the process a jail's whole block runs in. The daemon starts it under the
//! scope's composed confinement (ADR-0086), hands it one end of a Unix socket as a file
//! descriptor named by `AFKD_JAIL_CHANNEL`, and tells it what its seams are built from as
//! [`JailSetup`] arguments. It builds the seams the block's std calls reach, each inside the
//! confinement it was started under, runs the block the daemon sends over the channel and sends
//! how it ended. What it cannot do for itself it asks the daemon: the trace, the lanes, the
//! plugins and the cgroup leaves of its own spawns.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use afkd_bwrap::{BwrapConfiner, JailNet};
use afkd_engine::daemoncall::DaemonDialer;
use afkd_engine::eval::{ChildParts, Interpreter, JailChannel};
use afkd_engine::skills::SkillPrep;
use afkd_plugin_host::plugincall::ProviderSettings;
use afkd_sandbox::{ConfinementError, Confiner, ResolvedPolicy};
use afkd_system::cgroup::MemoryCeilings;
use afkd_system::command::ShellCommandRunner;
pub use afkd_system::jail::JAIL_EVAL;
use afkd_system::jail::{JailSetup, ProcessJail, CHANNEL_VAR};
use afkd_system::jailchannel::SocketLink;
use afkd_system::tools::{afkd_binary, SocketToolHost};
use afkd_system::{
    ChildProcessGroups, GitWorktrees, RealFileSystem, SystemClock, SystemHost, SystemLogClock,
    SystemRandom, SystemWallClock, UreqHttp,
};

use crate::factories::{build_worker_router, ProviderRegistry};

/// The descriptor number `value`, the text of the channel variable, names, or why it names none.
///
/// # Errors
///
/// `Err` names the variable: it is unset, or holds no descriptor number a process can hold a
/// channel on (the three standard streams are not).
pub(crate) fn channel_fd(value: Option<&str>) -> Result<RawFd, String> {
    let Some(value) = value else {
        return Err(format!(
            "{CHANNEL_VAR} is not set: afkd jail-eval is started by afkd, which gives it its channel"
        ));
    };
    match value.parse::<RawFd>() {
        Ok(fd) if fd > 2 => Ok(fd),
        _ => Err(format!(
            "{CHANNEL_VAR} is {value:?}, not the number of a descriptor"
        )),
    }
}

/// A confiner that refuses every policy, with the reason this process cannot tell what its jail
/// reaches.
struct RefusingConfiner(String);

impl Confiner for RefusingConfiner {
    fn confine(
        &self,
        _policy: &ResolvedPolicy,
    ) -> Result<afkd_engine::sandbox::LaunchPlan, ConfinementError> {
        Err(ConfinementError::new(self.0.clone()))
    }
}

/// Runs `afkd jail-eval` with the arguments after the command, `args`: gives the process's
/// exit code, 0 when the daemon was told how the block ended, else 1 with why on stderr.
/// `dialer` dials the calls of a remote daemon, which are made from inside the jail.
#[must_use]
pub fn run(args: &[OsString], dialer: Arc<dyn DaemonDialer>) -> i32 {
    match serve(args, dialer) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("afkd jail-eval: {why}");
            1
        }
    }
}

/// Takes the channel's descriptor out of this process's environment: read, removed, so `env.get`
/// and every child of the jail never sees it, and made close-on-exec again, so no child
/// inherits the descriptor either. Before any thread starts.
fn take_channel() -> Result<UnixStream, String> {
    let value = std::env::var(CHANNEL_VAR).ok();
    let fd = channel_fd(value.as_deref())?;
    // SAFETY: nothing else is running yet, so no other thread reads or writes the environment.
    unsafe { std::env::remove_var(CHANNEL_VAR) };
    // SAFETY: only reads the descriptor's flags, and errors for a descriptor that is not open.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!(
            "{CHANNEL_VAR} names descriptor {fd}, which is not open: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: the descriptor is open, and the daemon handed it to this process alone, so
    // nothing else owns it.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: sets a flag on a descriptor this process owns.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!(
            "descriptor {fd} cannot be made close-on-exec: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(UnixStream::from(owned))
}

/// The jail's whole life: connect, build the seams, run the block, say how it ended.
fn serve(args: &[OsString], dialer: Arc<dyn DaemonDialer>) -> Result<(), String> {
    let stream = take_channel()?;
    let setup = JailSetup::from_args(args)?;
    let channel = JailChannel::connect(Arc::new(SocketLink::new(stream)))?;

    // This process's own spawns nest under the jail it was started in, and ask the daemon for
    // their cgroup leaves.
    let confiner = BwrapConfiner::new(afkd_binary(), setup.bwrap.clone());
    let confiner: Box<dyn Confiner> = match JailNet::from_process_env() {
        None => Box::new(confiner),
        Some(Ok(jail)) => Box::new(confiner.with_jail_net(jail)),
        Some(Err(why)) => Box::new(RefusingConfiner(why.to_string())),
    };
    let groups = ChildProcessGroups::build(
        Some(confiner),
        Arc::new(MemoryCeilings::Remote(channel.leaves())),
    );

    // The agents the daemon runs itself are sent up; the rest run here, under this confinement.
    let local: Vec<_> = channel
        .agents()
        .iter()
        .filter(|agent| !channel.daemon_kinds().contains_key(&agent.worker_kind))
        .cloned()
        .collect();
    let (worker, _requirements) = build_worker_router(
        &ProviderRegistry::builtin(),
        &local,
        &groups,
        &ProviderSettings::new(BTreeMap::new()),
    )
    .map_err(|why| why.to_string())?;

    let output = channel.output();
    let mut commands = ShellCommandRunner::new(Arc::clone(&groups), setup.line_prefix())
        .with_sink(Arc::clone(&output));
    if setup.untagged {
        commands = commands.with_untagged_output();
    }
    let worktrees = GitWorktrees::new(setup.repo.clone(), Arc::clone(&groups))
        .with_namespace(setup.namespace.clone());
    // A jail inside this one makes its `TMPDIR` in this one's, the one place bound here.
    let jails =
        ProcessJail::new(Arc::clone(&groups), setup, output).with_tmp_root(std::env::temp_dir());
    let (fs, clock, unix, host, random, http, tools) = (
        RealFileSystem,
        SystemClock,
        SystemWallClock,
        SystemHost,
        SystemRandom,
        UreqHttp::from_env(),
        SocketToolHost::default(),
    );
    let skill_prep = SkillPrep::default();
    let seams = Interpreter::new(
        &*worker,
        &commands,
        &fs,
        &worktrees,
        &[],
        &[],
        groups.as_ref(),
        &clock,
        &unix,
        &host,
        &random,
        &http,
        &[],
        &skill_prep,
    )
    .with_tools(&tools)
    .with_jails(&jails);
    let parts = ChildParts {
        dialer,
        log_clock: Arc::new(SystemLogClock::new()),
    };
    channel.run(&seams, parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_fd_is_a_number_past_the_standard_streams() {
        assert_eq!(channel_fd(Some("7")), Ok(7));
        assert_eq!(channel_fd(Some("3")), Ok(3));
    }

    #[test]
    fn an_unset_non_numeric_or_negative_channel_names_the_variable() {
        for value in [
            None,
            Some(""),
            Some("seven"),
            Some("-1"),
            Some("7 "),
            Some("0"),
            Some("2"),
        ] {
            let why = channel_fd(value).unwrap_err();
            assert!(why.contains(CHANNEL_VAR), "{value:?}: {why}");
        }
        assert!(channel_fd(None).unwrap_err().contains("is not set"));
        assert!(channel_fd(Some("-1")).unwrap_err().contains("-1"));
    }
}
