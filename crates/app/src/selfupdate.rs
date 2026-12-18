//! `afk self-update`: replace the installed `afk` and `afkd` with the newest release
//! binaries of their channel, as a pair at one version. The channel is the one the running
//! binary was built for, read from its build stamp, or the one a flag names. The release's
//! `SHA256SUMS` names the newest pair of this machine's platform: when both installed files
//! already hash to their sums, nothing else is fetched, and a missing `afkd` counts as
//! different. Otherwise each binary is downloaded beside its installed one and checked
//! against its sum, both are run once to read their versions, which must be the same line,
//! and `afkd` and then `afk` are renamed over the installed files.
//!
//! Every refusal comes before any request: a source build, a binary in a package manager's
//! directory, and a directory self-update cannot write, which the temp files the downloads
//! go into probe. The files are fetched from the same anonymous URLs as the install
//! script, under a base `AFKD_RELEASES_URL` replaces. The other running copies of both
//! binaries are found before the renames, while their `/proc` links still name their
//! paths: one a process manager runs is asked to drain, so its manager starts the new
//! binary.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};

use afkd_system::cgroup::own_unit;
use afkd_system::tools::PROXY_COMMAND;

/// Where the release files are published, unless `AFKD_RELEASES_URL` replaces it.
const DEFAULT_RELEASES_URL: &str = "https://github.com/afkd-sh/afkd/releases";

/// The variable that replaces [`DEFAULT_RELEASES_URL`], so the update can be tried against
/// release files served locally.
const RELEASES_URL_ENV: &str = "AFKD_RELEASES_URL";

/// The checksum file every release publishes beside its binaries, in `sha256sum` format.
const SUMS_FILE: &str = "SHA256SUMS";

/// The tag the nightly release is published under.
const NIGHTLY_TAG: &str = "nightly";

/// The `comm` of a service manager, the parent of a daemon its unit runs as the main process:
/// the system's `systemd` and a user's `systemd --user` both carry it.
const SERVICE_MANAGER_COMM: &str = "systemd";

/// The file name of the daemon binary, beside the running `afk`.
const AFKD_BINARY: &str = "afkd";

/// The prefix of the temp files the downloads go into, beside the installed binaries; the
/// target's file name and the pid follow, so the two never share a name.
const TEMP_PREFIX: &str = ".afkd-self-update-";

/// The mode the new binary is written with.
const BINARY_MODE: u32 = 0o755;

/// How long a connection may take to open, as the plugin fetch allows.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one request may take in all: a release binary of about 20 MB on a slow link.
const FETCH_TIMEOUT: Duration = Duration::from_mins(10);

/// The most `SHA256SUMS` may hold: two lines of about 90 bytes each are published.
const MAX_SUMS_BYTES: u64 = 64 * 1024;

/// The most a release binary may be: a release build is about 21 MB, an unstripped debug
/// build about 210 MB.
const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// The length of a SHA-256 sum in hex.
const SUM_HEX_LEN: usize = 64;

/// Bound on the `ETXTBSY` retry of the download's first run. A fork elsewhere in this
/// process inherits every open descriptor until its child execs, so it can briefly hold one
/// on the download after this process closed its own, and `execve` refuses a file open for
/// writing. About 500 ms of retry absorbs the window, as the spawn chokepoint's does.
const EXEC_ETXTBSY_RETRIES: u32 = 50;

/// How long the `ETXTBSY` retry waits between attempts.
const EXEC_ETXTBSY_BACKOFF: Duration = Duration::from_millis(10);

/// The directories a package manager installs into, where a binary is that manager's to
/// replace. `/usr/local/bin` is not one: the reference unit installs there by hand.
const PACKAGE_MANAGER_DIRS: [&str; 9] = [
    "/usr/bin",
    "/usr/sbin",
    "/bin",
    "/sbin",
    "/usr/lib",
    "/usr/libexec",
    "/nix/store",
    "/snap",
    "/home/linuxbrew/.linuxbrew",
];

/// A release channel: the newest stable release, or the nightly built from every master
/// push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The release marked latest, never the nightly.
    Stable,
    /// The `nightly` prerelease.
    Nightly,
}

impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        })
    }
}

/// What the running binary is, as its build stamp says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    /// Built from source, by cargo, an install script of the checkout or a distro.
    Source,
    /// A release binary of this channel.
    Release(Channel),
}

impl Build {
    /// Reads the `AFKD_NIGHTLY_COMMIT` build stamp: unset on a source build, empty on a
    /// stable release and the commit on a nightly.
    #[must_use]
    pub fn from_stamp(stamp: Option<&str>) -> Self {
        match stamp {
            None => Self::Source,
            Some("") => Self::Release(Channel::Stable),
            Some(_) => Self::Release(Channel::Nightly),
        }
    }
}

/// One update, as asked: everything [`self_update`] reads, so a test builds it by hand.
#[derive(Debug, Clone)]
pub struct Request {
    /// The `afk` binary to replace: the running one, its symlinks resolved.
    pub afk: PathBuf,
    /// The `afkd` binary to replace: `afkd` in the running binary's directory.
    pub afkd: PathBuf,
    /// What the running binary is.
    pub build: Build,
    /// The channel a flag named, if one did.
    pub channel: Option<Channel>,
    /// `AFKD_RELEASES_URL` as it was read, checked by [`self_update`].
    pub releases: Option<String>,
    /// The running binary's version line, as `--version` prints it.
    pub version: String,
    /// The proxy every request goes through, if one is set.
    pub proxy: Option<ureq::Proxy>,
}

impl Request {
    /// The request for the running binary: its path as `afk` and `afkd` beside it,
    /// `AFKD_RELEASES_URL` unchecked, so a source build is refused as one whatever the
    /// variable holds, and the proxy the environment names.
    ///
    /// # Errors
    ///
    /// Returns [`SelfUpdateFault::Locate`] when the running binary's path cannot be read.
    pub fn from_env(
        build: Build,
        channel: Option<Channel>,
        version: String,
    ) -> Result<Self, SelfUpdateFault> {
        // On Linux this reads `/proc/self/exe`, whose target has its symlinks resolved.
        let afk = std::env::current_exe().map_err(|source| SelfUpdateFault::Locate { source })?;
        let daemon = afk.parent().unwrap_or(Path::new("/")).join(AFKD_BINARY);
        Ok(Self {
            afk,
            afkd: daemon,
            build,
            channel,
            releases: std::env::var(RELEASES_URL_ENV).ok(),
            version,
            proxy: ureq::Proxy::try_from_env(),
        })
    }
}

/// How an update ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    /// Both installed binaries are the channel's newest: nothing was downloaded or changed.
    Newest {
        /// The channel checked.
        channel: Channel,
        /// The installed version line.
        version: String,
    },
    /// The installed pair was replaced.
    Updated {
        /// The replaced `afk`'s path.
        afk: PathBuf,
        /// The replaced `afkd`'s path.
        afkd: PathBuf,
        /// The channel they are on now.
        channel: Channel,
        /// The version line the running binary had.
        from: String,
        /// The version line both have now.
        to: String,
        /// The other processes that ran either replaced binary, found before the renames.
        copies: Vec<RunningCopy>,
    },
}

/// What self-update does with another process running the binary it replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    /// A daemon a service manager runs as its unit's main process: asked to drain, so its
    /// manager starts the new binary. Told by its parent being a `systemd` process *and* its
    /// cgroup being a `.service` unit's: a daemon started by hand and orphaned is
    /// re-parented to `systemd` too, but keeps its login session's or terminal's `.scope`,
    /// so it stays [`CopyKind::Other`] and is left running.
    Managed,
    /// Anything else, which nothing would start again: left running the old binary.
    Other,
}

/// Another process that ran one of the binaries when it was replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningCopy {
    /// Its pid.
    pub pid: u32,
    /// The binary it ran: the `afk` or the `afkd` path.
    pub exe: PathBuf,
    /// Its arguments, without the program name.
    pub args: Vec<String>,
    /// What self-update does with it.
    pub kind: CopyKind,
}

/// Why an update did not happen: one line each, saying what to do instead. Nothing was
/// replaced.
#[derive(Debug, thiserror::Error)]
pub enum SelfUpdateFault {
    /// The binary carries no release stamp.
    #[error(
        "this afkd was built from source, so self-update does not replace it: update it the \
         way it was installed, e.g. `git pull --ff-only && cargo xtask install` in its checkout"
    )]
    SourceBuild,
    /// The binary is in a package manager's directory.
    #[error(
        "{} is in {dir}, a package manager's directory, so self-update does not replace it: \
         update it with that package manager",
        exe.display()
    )]
    PackageManaged {
        /// The binary.
        exe: PathBuf,
        /// The package manager's directory it is in.
        dir: &'static str,
    },
    /// No release binary is built for this machine.
    #[error("no afkd release binary is published for {arch} {os}")]
    Platform {
        /// This machine's architecture.
        arch: &'static str,
        /// This machine's operating system.
        os: &'static str,
    },
    /// `AFKD_RELEASES_URL` is set to something that is not a URL to fetch from.
    #[error("{RELEASES_URL_ENV} is `{value}`, which is not an http:// or https:// URL")]
    ReleasesUrl {
        /// The variable's value.
        value: String,
    },
    /// The stable channel has no release yet.
    #[error(
        "no stable afkd release is published yet ({url} answered HTTP 404): \
         `afk self-update --nightly` installs the newest nightly"
    )]
    NoStable {
        /// The stable `SHA256SUMS` URL.
        url: String,
    },
    /// A request was answered with an error status.
    #[error("GET {url} answered HTTP {status}; nothing was replaced")]
    Http {
        /// The URL requested.
        url: String,
        /// The status it answered.
        status: u16,
    },
    /// A request failed on the way.
    #[error("GET {url} failed: {reason}; nothing was replaced")]
    Transport {
        /// The URL requested.
        url: String,
        /// What went wrong.
        reason: String,
    },
    /// A response is larger than its file can be.
    #[error(
        "{url} is larger than {cap} bytes, more than an afkd release file is; nothing was replaced"
    )]
    TooLarge {
        /// The URL requested.
        url: String,
        /// The most it may hold.
        cap: u64,
    },
    /// `SHA256SUMS` does not list one of this machine's binaries.
    #[error("{url} lists no {asset}, this machine's release binary; nothing was replaced")]
    NotListed {
        /// The `SHA256SUMS` URL.
        url: String,
        /// The binary's file name.
        asset: &'static str,
    },
    /// The download does not hash to the listed sum.
    #[error(
        "the download from {url} has SHA-256 {got}, but SHA256SUMS lists {expected}: \
         nothing was replaced"
    )]
    Mismatch {
        /// The binary's URL.
        url: String,
        /// The sum `SHA256SUMS` lists.
        expected: String,
        /// The download's sum.
        got: String,
    },
    /// The binary's directory cannot be written.
    #[error(
        "cannot write {} ({source}): the install belongs to another user or a package \
         manager, so update it the way it was installed",
        dir.display()
    )]
    Write {
        /// The binary's directory.
        dir: PathBuf,
        /// Why the temp file could not be made there.
        source: io::Error,
    },
    /// The download could not be written to its temp file.
    #[error("cannot save the download to {} ({source}); nothing was replaced", path.display())]
    Save {
        /// The temp file.
        path: PathBuf,
        /// Why the write failed.
        source: io::Error,
    },
    /// An installed binary could not be read to compare it with the release.
    #[error("cannot read {} to compare it with the release ({source})", exe.display())]
    Read {
        /// The installed binary.
        exe: PathBuf,
        /// Why the read failed.
        source: io::Error,
    },
    /// A verified download does not run on this machine.
    #[error("the download from {url} does not run here: {reason}; nothing was replaced")]
    DoesNotRun {
        /// The URL of the binary that failed.
        url: String,
        /// What running its `--version` did.
        reason: String,
    },
    /// The two downloads print different `--version` lines, so they are not one release.
    #[error(
        "the downloaded afk prints `{afk}` but the downloaded afkd prints `{afkd}`, so they are \
         not one version; nothing was replaced"
    )]
    VersionsDiffer {
        /// The `--version` line of the downloaded `afk`.
        afk: String,
        /// The `--version` line of the downloaded `afkd`.
        afkd: String,
    },
    /// The running binary's path cannot be read.
    #[error("cannot find the running afkd binary ({source})")]
    Locate {
        /// Why `current_exe` failed.
        source: io::Error,
    },
    /// The download could not be renamed over the installed binary.
    #[error("cannot replace {} ({source})", exe.display())]
    Replace {
        /// The installed binary.
        exe: PathBuf,
        /// Why the rename failed.
        source: io::Error,
    },
}

/// The temp file a download goes into, removed on drop unless it was renamed into place.
struct TempBinary {
    /// The file's path.
    path: PathBuf,
    /// Whether the file is still this guard's to remove.
    armed: bool,
}

impl TempBinary {
    /// Creates the temp file beside `exe`, named for it, mode [`BINARY_MODE`], and the
    /// handle to write it through. This is the probe for whether the binary's directory can
    /// be written.
    fn create(exe: &Path) -> Result<(Self, File), SelfUpdateFault> {
        let dir = exe.parent().unwrap_or(Path::new("/"));
        let name = exe.file_name().unwrap_or_default().to_string_lossy();
        let path = dir.join(format!("{TEMP_PREFIX}{name}-{}", std::process::id()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(BINARY_MODE)
            .open(&path)
            .map_err(|source| SelfUpdateFault::Write {
                dir: dir.to_owned(),
                source,
            })?;
        let guard = Self { path, armed: true };
        // Set the mode again: `open` applies the umask to it.
        file.set_permissions(Permissions::from_mode(BINARY_MODE))
            .map_err(|source| SelfUpdateFault::Write {
                dir: dir.to_owned(),
                source,
            })?;
        Ok((guard, file))
    }

    /// Renames the file over `exe`, and leaves it there.
    fn rename_over(mut self, exe: &Path) -> Result<(), SelfUpdateFault> {
        std::fs::rename(&self.path, exe).map_err(|source| SelfUpdateFault::Replace {
            exe: exe.to_owned(),
            source,
        })?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for TempBinary {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Replaces `req.afk` and `req.afkd` with the newest release binaries of their channel,
/// unless both already are those binaries. `downloading` is handed each binary's URL, `afk`
/// first, before its download starts.
///
/// Every refusal and every fault that needs no request comes first, so a request is only
/// made for an install self-update may replace. The two downloads are each checked against
/// their sum and run for their version, which must be the same line, before either file is
/// replaced; then `afkd` is renamed into place, then `afk`.
///
/// # Errors
///
/// Returns a [`SelfUpdateFault`] for a refusal (a source build, a package manager's
/// directory, a directory it cannot write), a bad `AFKD_RELEASES_URL`, an unknown platform,
/// a failed or refused request, a download that does not match its sum or does not run, two
/// downloads of different versions, and a rename that fails. Nothing has been replaced
/// then, unless the second rename, of `afk`, is the one that fails: `afkd` is new by then.
pub fn self_update(req: &Request, downloading: &dyn Fn(&str)) -> Result<Done, SelfUpdateFault> {
    let Build::Release(built) = req.build else {
        return Err(SelfUpdateFault::SourceBuild);
    };
    for exe in [&req.afk, &req.afkd] {
        if let Some(dir) = package_manager_dir(exe) {
            return Err(SelfUpdateFault::PackageManaged {
                exe: exe.clone(),
                dir,
            });
        }
    }
    let base = releases_base(req.releases.as_deref())?;
    // `cli` is the `afk` binary and `daemon` the `afkd` one, named apart for the lints.
    let (cli_asset, daemon_asset) = assets()?;
    let channel = req.channel.unwrap_or(built);
    let (cli_temp, cli_file) = TempBinary::create(&req.afk)?;
    let (daemon_temp, daemon_file) = TempBinary::create(&req.afkd)?;

    let agent = agent_config(req.proxy.clone()).new_agent();
    let sums_url = release_url(&base, channel, SUMS_FILE);
    let sums = match get(&agent, &sums_url) {
        // Every release publishes its `SHA256SUMS`, so none at `latest` means no stable
        // release yet. A 404 later, on a binary, is a broken release instead.
        Err(SelfUpdateFault::Http { status: 404, .. }) if channel == Channel::Stable => {
            return Err(SelfUpdateFault::NoStable { url: sums_url });
        }
        sums => sums?,
    }
    .into_body()
    .into_with_config()
    .limit(MAX_SUMS_BYTES)
    .read_to_string()
    .map_err(|err| body_fault(&sums_url, MAX_SUMS_BYTES, &err))?;
    let listed = |asset: &'static str| {
        listed_sum(&sums, asset).ok_or_else(|| SelfUpdateFault::NotListed {
            url: sums_url.clone(),
            asset,
        })
    };
    let cli_expected = listed(cli_asset)?;
    let daemon_expected = listed(daemon_asset)?;
    if installed_sum(&req.afk)?.as_deref() == Some(cli_expected.as_str())
        && installed_sum(&req.afkd)?.as_deref() == Some(daemon_expected.as_str())
    {
        return Ok(Done::Newest {
            channel,
            version: req.version.clone(),
        });
    }

    let cli_url = release_url(&base, channel, cli_asset);
    let daemon_url = release_url(&base, channel, daemon_asset);
    for (url, temp, file, expected) in [
        (&cli_url, &cli_temp, cli_file, &cli_expected),
        (&daemon_url, &daemon_temp, daemon_file, &daemon_expected),
    ] {
        downloading(url);
        download(&agent, url, temp, file, expected)?;
    }
    let version_line = |url: &String, temp: &TempBinary| {
        version_of(&temp.path).map_err(|reason| SelfUpdateFault::DoesNotRun {
            url: url.clone(),
            reason,
        })
    };
    let cli_version = version_line(&cli_url, &cli_temp)?;
    let daemon_version = version_line(&daemon_url, &daemon_temp)?;
    if cli_version != daemon_version {
        return Err(SelfUpdateFault::VersionsDiffer {
            afk: cli_version,
            afkd: daemon_version,
        });
    }

    // Read the copies before the renames: after one their `exe` links read `… (deleted)`.
    let mut copies = running_copies(&req.afkd);
    copies.extend(running_copies(&req.afk));
    daemon_temp.rename_over(&req.afkd)?;
    cli_temp.rename_over(&req.afk)?;
    Ok(Done::Updated {
        afk: req.afk.clone(),
        afkd: req.afkd.clone(),
        channel,
        from: req.version.clone(),
        to: cli_version,
        copies,
    })
}

/// Downloads `url` into `temp` through `file`, which it closes, and checks the download
/// against the sum `expected`.
fn download(
    agent: &ureq::Agent,
    url: &str,
    temp: &TempBinary,
    mut file: File,
    expected: &str,
) -> Result<(), SelfUpdateFault> {
    let body = get(agent, url)?
        .into_body()
        .into_with_config()
        .limit(MAX_BINARY_BYTES)
        .reader();
    let got = save(body, &mut file, &temp.path, url)?;
    // Close this process's write descriptor before the download is run.
    drop(file);
    if got != expected {
        return Err(SelfUpdateFault::Mismatch {
            url: url.to_owned(),
            expected: expected.to_owned(),
            got,
        });
    }
    Ok(())
}

/// Asks the daemon `pid` to drain and exit, as `systemctl restart` does: its process
/// manager then starts the new binary.
///
/// # Errors
///
/// Returns the error `kill` reports, or an `InvalidInput` error for a pid that names no
/// single process.
pub fn ask_to_restart(pid: u32) -> io::Result<()> {
    // A pid of 0 would signal this process's own group, and one past `pid_t` a group by its
    // negation: neither names a daemon.
    let target = match libc::pid_t::try_from(pid) {
        Ok(target) if target > 0 => target,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{pid} is not a process id"),
            ))
        }
    };
    // SAFETY: `kill` with a positive pid and a valid signal number.
    if unsafe { libc::kill(target, libc::SIGTERM) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The releases base: [`DEFAULT_RELEASES_URL`] when the variable is unset or empty, or else
/// its http(s) value, one trailing `/` trimmed.
fn releases_base(value: Option<&str>) -> Result<String, SelfUpdateFault> {
    let value = match value {
        None | Some("") => return Ok(DEFAULT_RELEASES_URL.to_owned()),
        Some(value) => value,
    };
    if !value.starts_with("http://") && !value.starts_with("https://") {
        return Err(SelfUpdateFault::ReleasesUrl {
            value: value.to_owned(),
        });
    }
    Ok(value.strip_suffix('/').unwrap_or(value).to_owned())
}

/// The URL of `file` in the newest release of `channel`, as the release host serves it
/// anonymously and the install script fetches it.
fn release_url(base: &str, channel: Channel, file: &str) -> String {
    match channel {
        Channel::Stable => format!("{base}/latest/download/{file}"),
        Channel::Nightly => format!("{base}/download/{NIGHTLY_TAG}/{file}"),
    }
}

/// This machine's release binaries, `afk` then `afkd`, by the names the release workflow
/// publishes.
fn assets() -> Result<(&'static str, &'static str), SelfUpdateFault> {
    use std::env::consts::{ARCH, OS};
    match (OS, ARCH) {
        ("linux", "x86_64") => Ok(("afk-x86_64-linux", "afkd-x86_64-linux")),
        ("linux", "aarch64") => Ok(("afk-aarch64-linux", "afkd-aarch64-linux")),
        (os, arch) => Err(SelfUpdateFault::Platform { arch, os }),
    }
}

/// The sum `sums` lists for `asset`, lowercased: a `sha256sum` line is 64 hex digits, a
/// space, a space or a `*`, and the file name. A blank or malformed line is skipped.
fn listed_sum(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hex, rest) = line.split_at_checked(SUM_HEX_LEN)?;
        let name = rest.strip_prefix(' ')?.strip_prefix([' ', '*'])?;
        (name == asset && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| hex.to_ascii_lowercase())
    })
}

/// The package manager's directory `exe` is in, if it is in one, compared by path
/// components, so `/usr/binx` is not `/usr/bin`.
fn package_manager_dir(exe: &Path) -> Option<&'static str> {
    PACKAGE_MANAGER_DIRS
        .into_iter()
        .find(|dir| exe.starts_with(dir))
}

/// The other processes running `exe`, each with what self-update does with it. A tool
/// proxy is left out, and so is an entry `/proc` does not let this user read. Each copy
/// records `exe` as the binary it ran.
fn running_copies(exe: &Path) -> Vec<RunningCopy> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let own = std::process::id();
    let mut copies: Vec<RunningCopy> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            if pid == own || std::fs::read_link(entry.path().join("exe")).ok()? != exe {
                return None;
            }
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            let args: Vec<String> = cmdline
                .split(|byte| *byte == 0)
                .skip(1)
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            // `cmdline` ends in a NUL, which splits off one empty word after the last.
            let args = match args.split_last() {
                Some((last, rest)) if last.is_empty() => rest.to_vec(),
                _ => args,
            };
            let under_manager = parent_of(&entry.path()).is_some_and(is_service_manager)
                && std::fs::read_to_string(entry.path().join("cgroup"))
                    .is_ok_and(|cgroup| runs_as_service(&cgroup));
            let kind = copy_kind(&args, under_manager)?;
            Some(RunningCopy {
                pid,
                exe: exe.to_owned(),
                args,
                kind,
            })
        })
        .collect();
    copies.sort_by_key(|copy| copy.pid);
    copies
}

/// What self-update does with a copy run with `args`, which a service manager runs as a
/// `.service` unit's process when `under_manager`, or `None` for a daemon's tool proxy, which
/// belongs to one agent send and ends with it.
fn copy_kind(args: &[String], under_manager: bool) -> Option<CopyKind> {
    if args.first().is_some_and(|word| word == PROXY_COMMAND) {
        return None;
    }
    Some(if under_manager {
        CopyKind::Managed
    } else {
        CopyKind::Other
    })
}

/// The parent of the process whose `/proc` entry is `proc_dir`, if `/proc` tells.
fn parent_of(proc_dir: &Path) -> Option<u32> {
    std::fs::read_to_string(proc_dir.join("stat"))
        .ok()
        .as_deref()
        .and_then(parent_pid)
}

/// Whether the process `pid` is a service manager: a process named `systemd`. One that cannot
/// be read is not.
fn is_service_manager(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .is_ok_and(|comm| comm.trim_end() == SERVICE_MANAGER_COMM)
}

/// Whether the process whose `/proc/<pid>/cgroup` body is `cgroup` runs in a `.service` unit,
/// as a daemon its manager started does, and not in a `.scope` such as a login session's or a
/// terminal's, which a daemon started by hand keeps when it is re-parented to `systemd`.
fn runs_as_service(cgroup: &str) -> bool {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .and_then(own_unit)
        .is_some_and(|(_, unit)| unit.ends_with(".service"))
}

/// The parent's pid in a `/proc/<pid>/stat` line, `pid (comm) state ppid …`. The `comm` may
/// hold spaces and parentheses, so the fields are read past the last `)`.
fn parent_pid(stat: &str) -> Option<u32> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm.split_whitespace().nth(1)?.parse().ok()
}

/// The HTTP client every request of one update shares.
fn agent_config(proxy: Option<ureq::Proxy>) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(FETCH_TIMEOUT))
        .proxy(proxy)
        .build()
}

/// GETs `url`, with an error status or a failed request as its fault.
fn get(
    agent: &ureq::Agent,
    url: &str,
) -> Result<ureq::http::Response<ureq::Body>, SelfUpdateFault> {
    agent.get(url).call().map_err(|err| match err {
        ureq::Error::StatusCode(status) => SelfUpdateFault::Http {
            url: url.to_owned(),
            status,
        },
        other => SelfUpdateFault::Transport {
            url: url.to_owned(),
            reason: other.to_string(),
        },
    })
}

/// The fault for a body read that failed: over its cap, or broken on the way.
fn body_fault(url: &str, cap: u64, err: &(dyn std::error::Error + 'static)) -> SelfUpdateFault {
    // A capped reader reports the cap as a `ureq::Error`, wrapped in an `io::Error` when it
    // is read through `Read`.
    let ureq_err = err.downcast_ref::<ureq::Error>().or_else(|| {
        err.downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    });
    if let Some(ureq::Error::BodyExceedsLimit(_)) = ureq_err {
        return SelfUpdateFault::TooLarge {
            url: url.to_owned(),
            cap,
        };
    }
    SelfUpdateFault::Transport {
        url: url.to_owned(),
        reason: err.to_string(),
    }
}

/// Streams `body` into `file`, returning its SHA-256 in lowercase hex.
fn save(
    mut body: impl Read,
    file: &mut File,
    path: &Path,
    url: &str,
) -> Result<String, SelfUpdateFault> {
    let saving = |source| SelfUpdateFault::Save {
        path: path.to_owned(),
        source,
    };
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let read = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(body_fault(url, MAX_BINARY_BYTES, &err)),
        };
        hasher.update(&buf[..read]);
        file.write_all(&buf[..read]).map_err(saving)?;
    }
    file.sync_all().map_err(saving)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// The SHA-256 of the file at `exe`, in lowercase hex.
fn file_sum(exe: &Path) -> Result<String, SelfUpdateFault> {
    let reading = |source| SelfUpdateFault::Read {
        exe: exe.to_owned(),
        source,
    };
    let mut file = File::open(exe).map_err(reading)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).map_err(reading)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// The SHA-256 of the installed file at `path` in lowercase hex, or `None` when there is
/// no such file: a missing sibling counts as different from the release.
fn installed_sum(path: &Path) -> Result<Option<String>, SelfUpdateFault> {
    match file_sum(path) {
        Err(SelfUpdateFault::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        sum => sum.map(Some),
    }
}

/// The first line `<binary> --version` prints, or why it did not run.
fn version_of(binary: &Path) -> Result<String, String> {
    let mut retries = 0;
    let output = loop {
        let run = Command::new(binary)
            .arg("--version")
            .stdin(Stdio::null())
            .output();
        match run {
            Ok(output) => break output,
            Err(err)
                if err.raw_os_error() == Some(libc::ETXTBSY) && retries < EXEC_ETXTBSY_RETRIES =>
            {
                retries += 1;
                std::thread::sleep(EXEC_ETXTBSY_BACKOFF);
            }
            Err(err) => return Err(err.to_string()),
        }
    };
    let first = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    if !output.status.success() {
        let said = first(&output.stderr);
        return Err(if said.is_empty() {
            format!("its --version {}", output.status)
        } else {
            format!("its --version {}: {said}", output.status)
        });
    }
    let version = first(&output.stdout);
    if version.is_empty() {
        return Err("its --version printed nothing".to_owned());
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// A sum of 64 hex digits, each `digit`.
    fn sum(digit: char) -> String {
        std::iter::repeat_n(digit, SUM_HEX_LEN).collect()
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn a_build_stamp_names_source_stable_or_nightly() {
        assert_eq!(Build::from_stamp(None), Build::Source, "no stamp: source");
        assert_eq!(
            Build::from_stamp(Some("")),
            Build::Release(Channel::Stable),
            "an empty stamp: a stable tag"
        );
        assert_eq!(
            Build::from_stamp(Some("d6dc0f4e8a1b2c3d4e5f60718293a4b5c6d7e8f9")),
            Build::Release(Channel::Nightly),
            "a commit: the nightly"
        );
    }

    #[test]
    fn the_release_urls_follow_the_install_scripts_layout() {
        let base = "https://github.com/afkd-sh/afkd/releases";
        assert_eq!(
            release_url(base, Channel::Stable, "afkd-x86_64-linux"),
            "https://github.com/afkd-sh/afkd/releases/latest/download/afkd-x86_64-linux"
        );
        assert_eq!(
            release_url(base, Channel::Stable, SUMS_FILE),
            "https://github.com/afkd-sh/afkd/releases/latest/download/SHA256SUMS"
        );
        assert_eq!(
            release_url(base, Channel::Nightly, "afkd-aarch64-linux"),
            "https://github.com/afkd-sh/afkd/releases/download/nightly/afkd-aarch64-linux"
        );
        assert_eq!(
            release_url(base, Channel::Nightly, SUMS_FILE),
            "https://github.com/afkd-sh/afkd/releases/download/nightly/SHA256SUMS"
        );
    }

    #[test]
    fn the_releases_base_is_github_unless_the_variable_replaces_it() {
        assert_eq!(releases_base(None).unwrap(), DEFAULT_RELEASES_URL, "unset");
        assert_eq!(
            releases_base(Some("")).unwrap(),
            DEFAULT_RELEASES_URL,
            "empty"
        );
        assert_eq!(
            releases_base(Some("http://127.0.0.1:8080/")).unwrap(),
            "http://127.0.0.1:8080",
            "one trailing slash trimmed"
        );
        assert_eq!(
            releases_base(Some("https://mirror.example/afkd/releases")).unwrap(),
            "https://mirror.example/afkd/releases",
            "an https base kept whole"
        );
        for bad in ["ftp://x", "releases", "HTTP-ish://x", " https://x"] {
            let fault = releases_base(Some(bad)).unwrap_err();
            assert!(
                matches!(&fault, SelfUpdateFault::ReleasesUrl { value } if value == bad),
                "{bad:?} is refused, got {fault:?}"
            );
            assert!(
                fault.to_string().contains("AFKD_RELEASES_URL"),
                "the fault names the variable: {fault}"
            );
        }
    }

    #[test]
    fn listed_sum_reads_sha256sum_lines() {
        let (x86, arm) = (sum('a'), sum('b'));
        let published = format!("{x86}  afkd-x86_64-linux\n{arm}  afkd-aarch64-linux\n");
        assert_eq!(
            listed_sum(&published, "afkd-x86_64-linux"),
            Some(x86.clone())
        );
        assert_eq!(
            listed_sum(&published, "afkd-aarch64-linux"),
            Some(arm.clone())
        );

        let binary_mode = format!("{x86} *afkd-x86_64-linux\n");
        assert_eq!(
            listed_sum(&binary_mode, "afkd-x86_64-linux"),
            Some(x86.clone()),
            "a `*name` binary-mode line"
        );
        let crlf = format!("{arm}  afkd-aarch64-linux\r\n{x86}  afkd-x86_64-linux\r\n");
        assert_eq!(
            listed_sum(&crlf, "afkd-x86_64-linux"),
            Some(x86.clone()),
            "CRLF"
        );
        let blank = format!("\n\n{x86}  afkd-x86_64-linux\n");
        assert_eq!(
            listed_sum(&blank, "afkd-x86_64-linux"),
            Some(x86.clone()),
            "blank lines"
        );
        let prefix = format!("{arm}  afkd-x86_64-linux.old\n{x86}  afkd-x86_64-linux\n");
        assert_eq!(
            listed_sum(&prefix, "afkd-x86_64-linux"),
            Some(x86.clone()),
            "a name that only shares a prefix is another file"
        );
        let upper = format!("{}  afkd-x86_64-linux\n", sum('C'));
        assert_eq!(
            listed_sum(&upper, "afkd-x86_64-linux"),
            Some(sum('c')),
            "an uppercase sum is taken lowercased"
        );
        let short = format!("{}  afkd-x86_64-linux\n", &x86[1..]);
        assert_eq!(
            listed_sum(&short, "afkd-x86_64-linux"),
            None,
            "a 63-digit sum is no sum"
        );
        let not_hex = format!("{}g  afkd-x86_64-linux\n", &x86[1..]);
        assert_eq!(
            listed_sum(&not_hex, "afkd-x86_64-linux"),
            None,
            "a non-hex digit"
        );
        let wide = format!("{}日  afkd-x86_64-linux\n", &x86[3..]);
        assert_eq!(
            listed_sum(&wide, "afkd-x86_64-linux"),
            None,
            "a wide character across the sum's end"
        );
        let one_space = format!("{x86} afkd-x86_64-linux\n");
        assert_eq!(
            listed_sum(&one_space, "afkd-x86_64-linux"),
            None,
            "one space is not the format"
        );
        assert_eq!(
            listed_sum(&format!("{arm}  afkd-aarch64-linux\n"), "afkd-x86_64-linux"),
            None,
            "an absent asset"
        );
        assert_eq!(listed_sum("", "afkd-x86_64-linux"), None, "an empty file");
    }

    #[test]
    fn listed_sum_reads_each_binary_of_the_pair() {
        let names = [
            "afk-x86_64-linux",
            "afkd-x86_64-linux",
            "afk-aarch64-linux",
            "afkd-aarch64-linux",
        ];
        let sums = ['1', '2', '3', '4'].map(sum);
        let published = sums
            .iter()
            .zip(names)
            .fold(String::new(), |mut out, (sum, name)| {
                let _ = writeln!(out, "{sum}  {name}");
                out
            });
        for (name, expected) in names.into_iter().zip(&sums) {
            assert_eq!(
                listed_sum(&published, name).as_ref(),
                Some(expected),
                "{name} reads its own sum"
            );
        }

        let only_afk = format!("{}  afk-x86_64-linux\n", sum('1'));
        assert_eq!(
            listed_sum(&only_afk, "afkd-x86_64-linux"),
            None,
            "an afk line is not the afkd line"
        );
        assert_eq!(
            listed_sum(&only_afk, "afk-x86_64-linux"),
            Some(sum('1')),
            "the afk line reads its own sum"
        );
        let only_afkd = format!("{}  afkd-x86_64-linux\n", sum('2'));
        assert_eq!(
            listed_sum(&only_afkd, "afk-x86_64-linux"),
            None,
            "an afkd line is not the afk line"
        );
        assert_eq!(
            listed_sum(&only_afkd, "afkd-x86_64-linux"),
            Some(sum('2')),
            "the afkd line reads its own sum"
        );
    }

    #[test]
    fn the_assets_are_the_afk_and_afkd_of_this_machine() {
        if let Ok((afk, afkd)) = assets() {
            let arch = std::env::consts::ARCH;
            assert_eq!(afk, format!("afk-{arch}-linux"), "the afk asset");
            assert_eq!(afkd, format!("afkd-{arch}-linux"), "the afkd asset");
        }
    }

    #[test]
    fn a_package_managers_directory_is_refused_by_component() {
        for (exe, dir) in [
            ("/usr/bin/afk", "/usr/bin"),
            ("/usr/bin/afkd", "/usr/bin"),
            (
                "/nix/store/0c5ql3wbbxzhv4j5jgyws9fycgv8c4ac-afkd-0.2.598/bin/afk",
                "/nix/store",
            ),
            (
                "/nix/store/0c5ql3wbbxzhv4j5jgyws9fycgv8c4ac-afkd-0.2.598/bin/afkd",
                "/nix/store",
            ),
            ("/snap/afkd/1/afkd", "/snap"),
            ("/usr/libexec/afkd/afkd", "/usr/libexec"),
            (
                "/home/linuxbrew/.linuxbrew/bin/afkd",
                "/home/linuxbrew/.linuxbrew",
            ),
        ] {
            assert_eq!(
                package_manager_dir(Path::new(exe)),
                Some(dir),
                "{exe} is a package manager's"
            );
        }
        for exe in [
            "/usr/local/bin/afk",
            "/usr/local/bin/afkd",
            "/home/u/.local/bin/afkd",
            "/usr/binx/afkd",
            "/opt/afkd/bin/afkd",
            "/home/u/.cargo/bin/afkd",
        ] {
            assert_eq!(package_manager_dir(Path::new(exe)), None, "{exe} is not");
        }
    }

    #[test]
    fn a_copy_is_restarted_reported_or_left_out() {
        // A daemon a service manager runs is restarted, whatever it was started with.
        for managed in [
            &["--log-format", "json"][..],
            &["--log-format=json", "./daemon.afk"],
            &[],
        ] {
            assert_eq!(
                copy_kind(&args(managed), true),
                Some(CopyKind::Managed),
                "{managed:?} runs under a service manager"
            );
        }
        // One run by hand, or by a test, is reported, flag or no flag.
        for other in [
            &[][..],
            &["top"],
            &["--log-format", "json"],
            &["./daemon.afk"],
            &["./tool-proxy.afk"],
            &["--log-format", "json", "tool-proxy", "/tmp/s"],
        ] {
            assert_eq!(
                copy_kind(&args(other), false),
                Some(CopyKind::Other),
                "{other:?} is reported, not restarted"
            );
        }
        // A daemon's tool proxy is left out, whoever started it.
        for proxy in [
            &["tool-proxy", "/tmp/afkd-tools-x 日本/s"][..],
            &["tool-proxy"],
        ] {
            for under_manager in [false, true] {
                assert_eq!(
                    copy_kind(&args(proxy), under_manager),
                    None,
                    "{proxy:?} is a daemon's tool proxy, left out"
                );
            }
        }
    }

    #[test]
    fn only_a_service_units_process_counts_as_managed() {
        // The user's own manager unit, split so the line holds no address-shaped text.
        let user = concat!(
            "0::/user.slice/user-1000.slice/user",
            "@1000.service/app.slice"
        );
        for (cgroup, service) in [
            // A daemon's unit, system or user, or its `DelegateSubgroup=` leaf.
            ("0::/system.slice/afkd.service\n".to_owned(), true),
            (format!("{user}/afkd.service\n"), true),
            (
                "0::/system.slice/afkd.service/supervisor\n".to_owned(),
                true,
            ),
            // A hand-run daemon orphaned to systemd keeps its session's or terminal's scope.
            (
                "0::/user.slice/user-1000.slice/session-2.scope\n".to_owned(),
                false,
            ),
            (format!("{user}/app-gnome-terminal-1.scope\n"), false),
            ("0::/\n".to_owned(), false),
            (
                "1:name=systemd:/system.slice/afkd.service\n".to_owned(),
                false,
            ),
            (String::new(), false),
        ] {
            assert_eq!(runs_as_service(&cgroup), service, "{cgroup:?}");
        }
    }

    #[test]
    fn parent_pid_reads_past_a_comm_with_spaces_and_parens() {
        for (stat, ppid) in [
            ("4100 (afkd) S 1 4100 4100 0 -1 4194560", Some(1)),
            ("4100 (afkd) S 3871 4100 4100 0 -1 4194560", Some(3871)),
            // A comm may hold spaces, digits and parentheses of its own.
            ("4100 (a b) 1 (c) S 77 4100 4100 0", Some(77)),
            ("4100 (日本 (語)) R 9 4100", Some(9)),
            ("4100 (afkd) S", None),
            ("4100 (afkd) S x 4100", None),
            ("4100 afkd S 1", None),
            ("", None),
        ] {
            assert_eq!(parent_pid(stat), ppid, "{stat:?}");
        }
    }

    #[test]
    fn a_pid_that_names_no_process_is_never_signalled() {
        for pid in [0, u32::MAX] {
            let err = ask_to_restart(pid).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "pid {pid} is refused before `kill`"
            );
        }
    }
}
