//! afkd's bubblewrap confinement backend: the real [`afkd_sandbox::Confiner`] for Linux,
//! and the only place the tool name `bwrap` appears. It translates an already composed and
//! validated [`ResolvedPolicy`] into an argv prefix the spawn chokepoint prepends: afkd's own
//! network launcher, `afkd jail-net`, which raises the network walls (ADR-0084), then
//! `bwrap` for the filesystem and the process tree, by the absolute path the daemon found it
//! at. The meet, the structural dirs and key validation all happened in `afkd-sandbox`.
//!
//! A working dir no grant reaches ([`ResolvedPolicy::hidden_working_dir`]) is still where the
//! spawn starts: without a dir at that path `bwrap` would start the process in `/`, which
//! moves the current directory. So the backend makes an empty unwritable dir there, after
//! every bind, showing only what the grants put under it.
//!
//! A confiner that runs inside a jail with a network list, which a listed `afkd jail-net
//! --nest` gave a control socket (ADR-0084 §4), can be told so with
//! [`BwrapConfiner::with_jail_net`]: a spawn that reaches no more than that jail does gets
//! `bwrap` alone, under the filter the jail already holds, and a narrower one gets its own
//! `afkd jail-net`, which registers on the control socket.
//!
//! It makes one narrow, read-only host probe: on a merged-/usr host binding `/usr` does
//! not recreate the top-level `/bin`, `/lib`, `/lib64` and `/sbin` links, so a `/usr`-only
//! policy would leave no `/bin/sh` and no dynamic loader. The backend re-creates the
//! host's own top-level links with `--symlink`, which mounts nothing and so cannot widen
//! access; any probe error is skipped. The tests assert the argv without running `bwrap`.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use afkd_sandbox::{
    ConfinementError, Confiner, FsMode, LaunchPlan, Network, ResolvedPolicy, JAIL_NET,
    JAIL_NET_CONTROL, JAIL_PROXY_VARIABLES, NET_LAUNCHER,
};

/// Why a confiner with no launcher confines nothing.
const NO_LAUNCHER: &str = "afkd cannot find its own binary, which starts every jail";

/// Why a confiner with no `bwrap` confines nothing.
const NO_BWRAP: &str = "afkd cannot find bwrap on its PATH";

/// The launcher's flag that gives a listed jail's child a control socket (ADR-0084 §4).
const NEST_FLAG: &str = "--nest";

/// The hostname a jail sees, in place of the host's.
const JAIL_HOSTNAME: &str = "afkd-jail";

/// The bwrap confinement backend: the afkd binary that launches a sandbox's network walls
/// and the `bwrap` it starts, and nothing else, so one instance is shared across the
/// spawning threads.
#[derive(Debug, Default, Clone)]
pub struct BwrapConfiner {
    /// The afkd binary run as `afkd jail-net`, or `None` when it could not be found, in
    /// which case every sandbox fails closed.
    launcher: Option<PathBuf>,
    /// The absolute path of `bwrap`, or `None` when it could not be found, in which case
    /// every sandbox fails closed. By path, since the launcher runs with the sandbox's
    /// environment, which may hold no `PATH` to find it by.
    bwrap: Option<PathBuf>,
    /// The files a jail child needs bound, worked out the first time they are asked for and
    /// kept for the confiner's life, an error too: the paths are fixed at construction, so
    /// every jail child fails the same way.
    images: OnceLock<Result<Vec<PathBuf>, ConfinementError>>,
    /// The jail this process runs in, when a listed `afkd jail-net --nest` around it gave it
    /// a control socket: its spawns nest under that jail's filter (ADR-0084 §4).
    jail: Option<JailNet>,
}

/// Two confiners are equal when they start sandboxes through the same paths and in the same
/// jail, whether or not either has worked out its jail images.
impl PartialEq for BwrapConfiner {
    fn eq(&self, other: &Self) -> bool {
        self.launcher == other.launcher && self.bwrap == other.bwrap && self.jail == other.jail
    }
}

impl Eq for BwrapConfiner {}

impl BwrapConfiner {
    /// A confiner whose sandboxes start through `launcher`, the afkd binary, which a sandbox
    /// with a network list also gets bound read-only, for `afkd jail-connect`, and then
    /// through `bwrap`, an absolute path.
    #[must_use]
    pub fn new(launcher: Option<PathBuf>, bwrap: Option<PathBuf>) -> Self {
        Self {
            launcher,
            bwrap,
            images: OnceLock::new(),
            jail: None,
        }
    }

    /// The same confiner as a child of the jail `jail` describes: a spawn that reaches no more
    /// than the jail does runs under the jail's own filter, and a narrower one registers its
    /// list on the jail's control socket.
    #[must_use]
    pub fn with_jail_net(mut self, jail: JailNet) -> Self {
        self.jail = Some(jail);
        self
    }
}

/// What a jail with a network list told its confined child (ADR-0084 §4): its own network,
/// and the variables a spawn under it carries on, since the spawn chokepoint clears a
/// confined child's environment.
#[derive(Clone, PartialEq, Eq)]
pub struct JailNet {
    /// The network the jail's own filter holds this process to.
    network: Network,
    /// The jail's two variables, then each proxy variable that was set, with its value.
    env: Vec<(String, String)>,
}

// Prints the variables' names without their values, which may carry a credential.
impl std::fmt::Debug for JailNet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("JailNet")
            .field("network", &self.network)
            .field("env", &env)
            .finish()
    }
}

impl JailNet {
    /// What the variables `var` reads say of the jail around this process: `None` with no
    /// control socket, which is no jail to nest under.
    ///
    /// # Errors
    ///
    /// A [`ConfinementError`] when there is a control socket and the jail's network is
    /// missing or not one: a confiner that cannot tell what the jail reaches cannot tell a
    /// spawn that reaches no more.
    pub fn learn(var: impl Fn(&str) -> Option<String>) -> Option<Result<Self, ConfinementError>> {
        let control = var(JAIL_NET_CONTROL)?;
        let network = match var(JAIL_NET) {
            Some(value) => Network::from_env_value(&value).map_err(|why| {
                ConfinementError::new(format!("{JAIL_NET} does not hold a network: {why}"))
            }),
            None => Err(ConfinementError::new(format!(
                "{JAIL_NET_CONTROL} is set and {JAIL_NET} is not"
            ))),
        };
        Some(network.map(|network| {
            let mut env = vec![
                (JAIL_NET_CONTROL.to_owned(), control),
                (JAIL_NET.to_owned(), network.to_env_value()),
            ];
            env.extend(
                JAIL_PROXY_VARIABLES
                    .iter()
                    .filter_map(|name| Some(((*name).to_owned(), var(name)?))),
            );
            Self { network, env }
        }))
    }

    /// The variables a spawn under the jail carries on: the jail's two, then each proxy
    /// variable that was set, with its value.
    #[must_use]
    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    /// [`JailNet::learn`] from this process's environment.
    ///
    /// # Errors
    ///
    /// As [`JailNet::learn`].
    #[must_use]
    pub fn from_process_env() -> Option<Result<Self, ConfinementError>> {
        Self::learn(|name| std::env::var(name).ok())
    }
}

impl Confiner for BwrapConfiner {
    /// Translates the already composed `policy` into its `bwrap` argv prefix:
    ///
    /// | composed input | argv |
    /// |---|---|
    /// | always | `<afkd> jail-net`, the network's lists as `--list ENTRY…`, then `--` |
    /// | always | `<bwrap> --die-with-parent --unshare-pid --unshare-uts` |
    /// | always | `--hostname afkd-jail --proc /proc --dev /dev` |
    /// | `fs (P, ReadOnly)` | `--ro-bind P P` |
    /// | `fs (P, ReadWrite)` | `--bind P P`, or `--dev-bind P P` at or under `/dev` |
    /// | a network list | `--ro-bind <afkd> <afkd>`, after every grant, so none hides it |
    /// | `hidden_working_dir D`, not under a recreated usrmerge link | `--perms 0555 --dir D` |
    /// | `hidden_working_dir D`, as above | `--chmod 0555 D`, right after that `--dir` |
    /// | each host usrmerge symlink over a bound read-only root | `--symlink TARGET /<name>` |
    /// | always | `--` |
    ///
    /// `<afkd>` and `<bwrap>` are the paths the confiner was given. Deny by default: nothing is
    /// bound that is not an `fs` entry, and the sandbox has no network of its own; the
    /// launcher's walls decide what it reaches.
    ///
    /// A confiner [with a jail](BwrapConfiner::with_jail_net) whose policy has a list, as a
    /// child of a jail that gave it a control socket, plans by what the spawn reaches:
    ///
    /// - The jail's own network: `<bwrap> …` alone, under the filter the jail has, with the
    ///   jail's variables and the proxy's in `env`.
    /// - Another list: the argv above, with only `AFKD_JAIL_NET_CONTROL` and `AFKD_JAIL_NET`
    ///   in `env`.
    /// - A network that reaches nothing: the argv above, with no `env`.
    ///
    /// # Errors
    ///
    /// A [`ConfinementError`] when the confiner has no launcher, failing closed rather than
    /// starting a sandbox whose network nothing walls, or no `bwrap`.
    fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
        // - `--die-with-parent` is a PDEATHSIG on bwrap's own child only; it is not inherited
        //   across a fork, so a backgrounded or `setsid` grandchild would outlive us.
        // - `--unshare-pid` makes the whole tree die with the step: bwrap's parent becomes
        //   pid 1, and when it is killed the kernel tears down every process in the
        //   namespace. It also makes `--proc` a private mount; with a shared pid namespace
        //   bubblewrap bind-mounts the host's procfs, exposing every process on the box.
        //   Mechanism, not policy, with no opt-out; pids become namespace-local.
        // - `--unshare-uts --hostname afkd-jail` gives the jail a hostname of its own: it sees
        //   `afkd-jail`, not the host's, and cannot set the host's. `--hostname` needs the
        //   UTS unshare, so the two go together.
        // - `--proc /proc` and `--dev /dev` are private and minimal, so deny-by-default holds,
        //   and mandatory: without `/dev/null` even the chokepoint's null stdin fails.
        let Some(launcher) = &self.launcher else {
            return Err(ConfinementError::new(NO_LAUNCHER));
        };
        let Some(bwrap) = &self.bwrap else {
            return Err(ConfinementError::new(NO_BWRAP));
        };
        let launcher = launcher.to_string_lossy().into_owned();
        let confined = bwrap_argv(policy, &launcher, bwrap);

        // Inside a jail that gave this process a control socket: the child mode.
        let mut env = Vec::new();
        if let Some(jail) = self
            .jail
            .as_ref()
            .filter(|_| !policy.network.reaches_nothing())
        {
            if policy.network == jail.network {
                // No more than the jail reaches: bwrap alone, under the filter the jail
                // already has, and the variables the chokepoint would clear.
                return Ok(LaunchPlan {
                    launcher: confined,
                    env: jail.env.clone(),
                });
            }
            // Narrower: a launcher of its own registers the list on the control socket, which
            // it finds by the two jail variables.
            env = jail
                .env
                .iter()
                .filter(|(name, _)| name == JAIL_NET_CONTROL || name == JAIL_NET)
                .cloned()
                .collect();
        }

        let mut argv: Vec<String> = vec![launcher, NET_LAUNCHER.to_owned()];
        argv.extend(policy.network.to_args());
        argv.push("--".to_owned());
        argv.extend(confined);
        Ok(LaunchPlan {
            launcher: argv,
            env,
        })
    }

    /// As [`Confiner::confine`], with `--nest` right after `jail-net` in every plan that starts
    /// with the launcher: a listed network then gives the jail child a control socket (ADR-0084
    /// §4), and `network []` has nothing to give, so the flag does nothing there. A confiner
    /// [with a jail](BwrapConfiner::with_jail_net) whose network is the policy's still plans
    /// `bwrap` alone, under the filter the jail already holds.
    ///
    /// # Errors
    ///
    /// As [`Confiner::confine`].
    fn confine_jail_child(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
        let mut plan = self.confine(policy)?;
        let starts_with_launcher = matches!(
            plan.launcher.as_slice(),
            [_, net, ..] if net == NET_LAUNCHER
        ) && self.launcher.as_ref().is_some_and(|launcher| {
            plan.launcher
                .first()
                .is_some_and(|first| Path::new(first) == launcher.as_path())
        });
        if starts_with_launcher {
            plan.launcher.insert(2, NEST_FLAG.to_owned());
        }
        Ok(plan)
    }

    /// The files a jail child needs to start inside the confinement, each listed by its path
    /// and by its resolved path, and bound at its own path and no directory above it where no
    /// read-only grant reaches it: afkd's binary and the shared objects mapped into this
    /// process, then `bwrap` and the shared objects its loader reports for it. Worked out once,
    /// by reading `/proc/self/maps` and running `bwrap --version` under the loader's trace, and
    /// kept, a failure too.
    ///
    /// # Errors
    ///
    /// A [`ConfinementError`] when the confiner has no launcher or no `bwrap`, when its maps
    /// cannot be read, when the probe of `bwrap` fails or finds a library it needs missing, or
    /// when an image cannot be resolved.
    fn jail_images(&self) -> Result<Vec<PathBuf>, ConfinementError> {
        self.images
            .get_or_init(|| resolve_images(self.launcher.as_deref(), self.bwrap.as_deref()))
            .clone()
    }
}

/// The `bwrap` part of a sandbox's argv: `bwrap`, its flags and binds for `policy`, then the
/// `--` the program follows. `launcher` is the afkd binary, which a sandbox with a list gets
/// bound read-only for `jail-connect`.
fn bwrap_argv(policy: &ResolvedPolicy, launcher: &str, bwrap: &Path) -> Vec<String> {
    let mut argv: Vec<String> = vec![bwrap.to_string_lossy().into_owned()];
    argv.extend(
        [
            "--die-with-parent",
            "--unshare-pid",
            "--unshare-uts",
            "--hostname",
            JAIL_HOSTNAME,
            "--proc",
            "/proc",
            "--dev",
            "/dev",
        ]
        .map(str::to_owned),
    );

    // The host's top-level links, read once for this plan. A read-only entry a recreated link
    // already reaches, such as the loader a jail child is given at `/lib64/…`, is left to the
    // link: bound at its own path it would make `/lib64` a directory in the sandbox, and a
    // sandbox nested in it would then find no `/lib64` to recreate.
    let links = host_top_links();
    let binds = without_paths_behind_links(&policy.fs, &links);

    // The composed `fs` is the whole grant, structural dirs included.
    let fs_map: BTreeMap<PathBuf, FsMode> = binds.iter().cloned().collect();
    let symlinks = usrmerge_links(&fs_map, &links);
    for (path, mode) in &binds {
        let p = path.to_string_lossy().into_owned();
        argv.push(bind_flag(path, *mode).to_owned());
        argv.push(p.clone());
        argv.push(p);
    }

    // `jail-connect` for a confined `ssh`, bound after every grant so a read-write one
    // above it neither hides nor opens it.
    if !policy.network.reaches_nothing() {
        argv.extend([
            "--ro-bind".to_owned(),
            launcher.to_owned(),
            launcher.to_owned(),
        ]);
    }

    // The working dir no grant reaches: an empty unwritable dir at its path, after every
    // bind so it holds only what the grants put under it. `--dir` leaves a directory a
    // grant's parents already created as it is, so the `--chmod` seals that one too. Not
    // under a link recreated below: the link reaches the path through a read-only root, and
    // a real dir there would make its `--symlink` fail.
    if let Some(dir) = policy
        .hidden_working_dir
        .as_ref()
        .filter(|dir| !symlinks.iter().any(|(_, link)| dir.starts_with(link)))
    {
        let dir = dir.to_string_lossy().into_owned();
        argv.extend(["--perms", "0555", "--dir"].map(str::to_owned));
        argv.push(dir.clone());
        argv.extend(["--chmod", "0555"].map(str::to_owned));
        argv.push(dir);
    }

    // After the binds, since bwrap applies argv in order and a link's target must be
    // bound first. Additive and fail-tolerant.
    for (target, link) in symlinks {
        argv.push("--symlink".to_owned());
        argv.push(target.to_string_lossy().into_owned());
        argv.push(link.to_string_lossy().into_owned());
    }

    // Everything after `--` is the program the chokepoint appends.
    argv.push("--".to_owned());
    argv
}

/// The files a jail child needs, sorted and without duplicates, each listed by its path and
/// by its resolved path: see [`BwrapConfiner::jail_images`].
fn resolve_images(
    launcher: Option<&Path>,
    bwrap: Option<&Path>,
) -> Result<Vec<PathBuf>, ConfinementError> {
    let launcher = launcher.ok_or_else(|| ConfinementError::new(NO_LAUNCHER))?;
    let bwrap = bwrap.ok_or_else(|| ConfinementError::new(NO_BWRAP))?;
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|err| {
        ConfinementError::new(format!("afkd cannot read the images it has mapped: {err}"))
    })?;
    let mut images = BTreeSet::new();
    images.insert(launcher.to_path_buf());
    images.extend(mapped_images(&maps));
    images.insert(bwrap.to_path_buf());
    images.extend(traced_images(&probe_bwrap(bwrap)?)?);
    with_resolved_paths(images)
}

/// `images` with each one's resolved path added, sorted and without duplicates. A loader may
/// name a library by a link, as Arch's does `/usr/lib/libcap.so.2`: the link is listed as
/// named, and its target beside it, so the file is reached whichever of the two a grant
/// covers.
///
/// # Errors
///
/// A [`ConfinementError`] naming the path and the error when an image cannot be resolved:
/// bwrap could not bind it either.
fn with_resolved_paths(mut images: BTreeSet<PathBuf>) -> Result<Vec<PathBuf>, ConfinementError> {
    let resolved = images
        .iter()
        .map(|image| {
            std::fs::canonicalize(image).map_err(|err| {
                ConfinementError::new(format!(
                    "afkd cannot resolve {}, which a jail child needs: {err}",
                    image.display()
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    images.extend(resolved);
    Ok(images.into_iter().collect())
}

/// What `bwrap --version` prints when its loader is asked to list what it loads. A plain
/// `Command`, not the spawn chokepoint's: a one-shot host probe, as the usrmerge one is, which
/// starts no child of a run. A traced loader lists the objects and exits 0 without running the
/// program, and a bwrap with no loader to trace, or one that ignores the trace, prints its
/// version and exits 0, so a clean exit is success whichever of the two printed.
fn probe_bwrap(bwrap: &Path) -> Result<String, ConfinementError> {
    let output = Command::new(bwrap)
        .arg("--version")
        .env_clear()
        .env("LD_TRACE_LOADED_OBJECTS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| {
            ConfinementError::new(format!(
                "afkd cannot probe {} for its shared objects: {err}",
                bwrap.display()
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or("").trim();
        return Err(ConfinementError::new(format!(
            "probing {} for its shared objects failed ({}): {first}",
            bwrap.display(),
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The executable files a `/proc/self/maps` body lists: the sixth field of each line whose
/// permissions hold `x`, when it is an absolute path of a file still there. A path may hold
/// spaces. `[vdso]`, `[heap]`, an anonymous mapping and a `memfd:` are no file, and a path the
/// kernel marks ` (deleted)` is gone.
fn mapped_images(maps: &str) -> Vec<PathBuf> {
    maps.lines()
        .filter_map(|line| {
            // address, permissions, offset, device, inode, then the path after its padding.
            let mut rest = line;
            let mut fields = [""; 5];
            for field in &mut fields {
                rest = rest.trim_start();
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                *field = &rest[..end];
                rest = &rest[end..];
            }
            let path = rest.trim_start();
            (fields[1].contains('x') && path.starts_with('/') && !path.ends_with(" (deleted)"))
                .then(|| PathBuf::from(path))
        })
        .collect()
}

/// The files a loader's trace of `bwrap` lists, as `LD_TRACE_LOADED_OBJECTS` prints it: `NAME =>
/// PATH (0x…)` gives `PATH`, a line of an absolute `PATH (0x…)` is the loader itself and gives
/// it, and a bare `NAME (0x…)`, the vDSO, gives nothing. A line of neither shape is the
/// program's own output, which a bwrap with no loader to trace prints in its place, and is
/// ignored, so a clean run with no loader line adds nothing beyond bwrap itself.
///
/// # Errors
///
/// A [`ConfinementError`] for `NAME => not found`: bwrap would fail to start in the jail.
fn traced_images(stdout: &str) -> Result<Vec<PathBuf>, ConfinementError> {
    let mut images = Vec::new();
    for line in stdout.lines().map(str::trim) {
        let address = line
            .strip_suffix(')')
            .and_then(|head| head.rsplit_once(" (0x"));
        if let Some((name, found)) = line.split_once(" => ") {
            let found = found.trim();
            if found == "not found" {
                return Err(ConfinementError::new(format!(
                    "bwrap needs {}, which its loader cannot find",
                    name.trim()
                )));
            }
            let path = found.rsplit_once(" (0x").map_or(found, |(path, _)| path);
            if path.starts_with('/') {
                images.push(PathBuf::from(path));
            }
        } else if let Some((path, _)) = address {
            if path.starts_with('/') {
                images.push(PathBuf::from(path));
            }
        }
    }
    Ok(images)
}

/// The `(target, link)` pairs to recreate with `bwrap --symlink` out of the host's top-level
/// `links`: the thin shell around [`usrmerge_symlink`].
fn usrmerge_links(
    fs: &BTreeMap<PathBuf, FsMode>,
    links: &[(OsString, PathBuf)],
) -> Vec<(PathBuf, PathBuf)> {
    links
        .iter()
        .filter_map(|(name, target)| usrmerge_symlink(name, target, fs))
        .collect()
}

/// Probes the host's top level once: each entry of `/` that is a link, with its target
/// verbatim, keeping a relative form such as `usr/bin`. Every error is skipped, since a
/// missing convenience link must never fail a spawn or alter a bind.
fn host_top_links() -> Vec<(OsString, PathBuf)> {
    let Ok(read_dir) = std::fs::read_dir("/") else {
        return Vec::new();
    };
    read_dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let host_path = Path::new("/").join(&name);
            let is_symlink =
                std::fs::symlink_metadata(&host_path).is_ok_and(|m| m.file_type().is_symlink());
            if !is_symlink {
                return None;
            }
            std::fs::read_link(&host_path)
                .ok()
                .map(|target| (name, target))
        })
        .collect()
}

/// `fs` without the entries a recreated top-level link already reaches: for a host link
/// `/<name>`, every entry under it goes when each is read-only, reaches through the
/// link a path whose grant in the rest of `fs` is a read-only root, and the rest of `fs`
/// recreates the link. Anything else keeps every entry under `/<name>`, and the link is then
/// not recreated, as [`usrmerge_symlink`]'s first rule says.
fn without_paths_behind_links(
    fs: &[(PathBuf, FsMode)],
    links: &[(OsString, PathBuf)],
) -> Vec<(PathBuf, FsMode)> {
    let mut left_to_links: Vec<PathBuf> = Vec::new();
    for (name, target) in links {
        let link = Path::new("/").join(name);
        let (behind, rest): (Vec<_>, Vec<_>) = fs
            .iter()
            .cloned()
            .partition(|(path, _)| path != &link && path.starts_with(&link));
        if behind.is_empty() {
            continue;
        }
        let rest: BTreeMap<PathBuf, FsMode> = rest.into_iter().collect();
        if usrmerge_symlink(name, target, &rest).is_none() {
            continue;
        }
        let Some(resolved) = normalize_lexical(&Path::new("/").join(target)) else {
            continue;
        };
        let reached = behind.iter().all(|(path, mode)| {
            *mode == FsMode::ReadOnly
                && path
                    .strip_prefix(&link)
                    .ok()
                    .and_then(|tail| normalize_lexical(&resolved.join(tail)))
                    .is_some_and(|through| read_only_root(&through, &rest))
        });
        if reached {
            left_to_links.push(link);
        }
    }
    fs.iter()
        .filter(|(path, _)| !left_to_links.iter().any(|link| path.starts_with(link)))
        .cloned()
        .collect()
}

/// The pure predicate: whether to recreate host top-level link `/<name>` → `target` as a
/// `bwrap --symlink`, given the composed `fs`. A link mounts nothing, so these conditions
/// are about never creating a dangling or misleading link. Recreate it only when:
///
/// 1. no `fs` key is `/<name>` or under it, so no explicit bind is shadowed or orphaned;
/// 2. the target, made absolute and lexically normalized so `..` cannot fool
///    `starts_with`, falls within a read-only grant; and
/// 3. that grant is the target's most specific one with no read-write ancestor, and the
///    target is not under `/proc`, `/dev`, `/sys`, `/run` or `/tmp`.
///
/// Driven entirely by the host's own links: nothing on a non-merged host.
fn usrmerge_symlink(
    name: &OsStr,
    target: &Path,
    fs: &BTreeMap<PathBuf, FsMode>,
) -> Option<(PathBuf, PathBuf)> {
    let link = Path::new("/").join(name);

    // (1) An exact key or any strict descendant: a `--symlink` over `/bin` would orphan
    // a real `/bin/foo` mountpoint.
    if fs.keys().any(|k| k == &link || k.starts_with(&link)) {
        return None;
    }

    // (2) Absolute, then lexically normalized; the emitted argument keeps the verbatim
    // form. A `..` escaping root is never recreated.
    let absolute = if target.is_absolute() {
        target.to_path_buf()
    } else {
        Path::new("/").join(target)
    };
    let resolved = normalize_lexical(&absolute)?;

    // (3) A read-only root, outside bwrap's own trees.
    read_only_root(&resolved, fs).then(|| (target.to_path_buf(), link))
}

/// Whether `resolved` lies outside bwrap's own synthesized and transient trees, under a
/// read-only grant of `fs` that is its most specific one and has no read-write ancestor: a
/// root, not a sealed island in a writable store. Anything else is conservatively refused.
fn read_only_root(resolved: &Path, fs: &BTreeMap<PathBuf, FsMode>) -> bool {
    const VOLATILE: [&str; 5] = ["/proc", "/dev", "/sys", "/run", "/tmp"];
    if VOLATILE.iter().any(|v| resolved.starts_with(v)) {
        return false;
    }

    // The longest covering grant: a path under a read-write root, or under a read-only
    // carve-out inside a read-write store, is not safe.
    let covering = fs
        .iter()
        .filter(|(p, _)| resolved.starts_with(p))
        .max_by_key(|(p, _)| p.components().count());

    matches!(
        covering,
        Some((p, FsMode::ReadOnly))
            if !fs
                .iter()
                .any(|(q, mode)| *mode == FsMode::ReadWrite && q != p && p.starts_with(q))
    )
}

/// Lexically normalize an absolute path without touching the filesystem: `.` dropped,
/// `..` popping a segment. `None` if a `..` would pop above root.
fn normalize_lexical(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut out: Vec<&OsStr> = Vec::new();
    for comp in path.components() {
        match comp {
            // The anchor, and a no-op.
            Component::RootDir | Component::CurDir => {}
            // Popping above root rejects.
            Component::ParentDir => {
                out.pop()?;
            }
            Component::Normal(seg) => out.push(seg),
            // Prefixes do not occur on unix absolute paths.
            Component::Prefix(_) => return None,
        }
    }
    let mut buf = PathBuf::from("/");
    for seg in out {
        buf.push(seg);
    }
    Some(buf)
}

/// The bind flag for one composed `fs` entry: `--ro-bind` for read-only, `--dev-bind` for
/// read-write at or under `/dev`, `--bind` otherwise.
///
/// A policy bind lands inside bwrap's synthesized `/dev`, and bwrap remounts a plain
/// `--bind` `MS_NODEV`, so a granted device node would arrive unopenable; `--dev-bind` is
/// the one bind that allows device access. Read-write only: a read-only mount stops
/// neither writes nor ioctls to a device, so it would promise what it does not deliver.
/// [`Path::starts_with`] compares components, so `/development` does not match. The rule
/// is syntactic on the path the author named, never a host probe, so nothing is widened
/// that the policy did not name.
fn bind_flag(path: &Path, mode: FsMode) -> &'static str {
    match mode {
        FsMode::ReadOnly => "--ro-bind",
        FsMode::ReadWrite if path.starts_with("/dev") => "--dev-bind",
        FsMode::ReadWrite => "--bind",
    }
}

/// Pure [`ResolvedPolicy`] → `bwrap` argv tests: each builds a composed policy
/// directly and asserts the assembled launcher without executing `bwrap`
/// (construction is string assembly; the live exec test is in `afkd-app`).
/// No `SettingsTree`/`SpawnDirs` appear here — this crate consumes only the
/// already-composed, already-validated policy.
#[cfg(test)]
mod tests {
    use super::*;
    use afkd_sandbox::Network;
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    /// Builds a [`ResolvedPolicy`] that reaches no network from `(path, mode)` fs entries.
    fn resolved(fs: &[(&str, FsMode)]) -> ResolvedPolicy {
        ResolvedPolicy {
            network: Network::default(),
            fs: fs.iter().map(|(p, m)| (PathBuf::from(p), *m)).collect(),
            hidden_working_dir: None,
            env: Vec::new(),
            memory: None,
            swap: None,
        }
    }

    /// The afkd binary the tests' confiner launches through.
    const AFKD: &str = "/opt/afkd/afkd";

    /// The `bwrap` the tests' confiner starts, where no search path would find it.
    const BWRAP: &str = "/opt/bubble wrap/bin/bwrap";

    /// A confiner launching through [`AFKD`] and [`BWRAP`].
    fn confiner() -> BwrapConfiner {
        BwrapConfiner::new(Some(PathBuf::from(AFKD)), Some(PathBuf::from(BWRAP)))
    }

    /// The argv `BwrapConfiner` produces for `policy`.
    fn launcher_for(policy: &ResolvedPolicy) -> Vec<String> {
        confiner()
            .confine(policy)
            .expect("a policy confines")
            .launcher
    }

    /// A `BTreeMap` policy fs from `(path, mode)` pairs, the shape the predicate
    /// consults (the canonical composed grant, keyed by path).
    fn fs_map(entries: &[(&str, FsMode)]) -> BTreeMap<PathBuf, FsMode> {
        entries
            .iter()
            .map(|(p, m)| (PathBuf::from(p), *m))
            .collect()
    }

    #[test]
    fn launcher_argv_per_policy() {
        use FsMode::{ReadOnly as Ro, ReadWrite as Rw};
        type Case<'a> = (&'a str, &'a [(&'a str, FsMode)], &'a [&'a str]);
        // The mechanism prefix every policy gets, in documented order: the launcher with no
        // list, then the lifetime flag, then the pid unshare that both tears the whole tree
        // down and makes the `/proc` mount private, then the jail's own hostname, then bwrap's
        // own minimal /proc and /dev.
        const PREFIX: [&str; 13] = [
            AFKD,
            "jail-net",
            "--",
            BWRAP,
            "--die-with-parent",
            "--unshare-pid",
            "--unshare-uts",
            "--hostname",
            "afkd-jail",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
        ];
        let awkward = "/home/åsa/My Projects/afkd — v2/data";
        // (label, fs, each entry's bind flag). The expected argv is PREFIX, `flag P P` per
        // entry in fs order, then `--`. A path is user data and the chokepoint execs this
        // vector with no shell, so each path must stay ONE element.
        let cases: &[Case<'_>] = &[
            (
                "the full documented order",
                &[("/data", Rw), ("/dev/dri", Rw), ("/usr", Ro)],
                &["--bind", "--dev-bind", "--ro-bind"],
            ),
            ("an empty grant binds no host path", &[], &[]),
            // `starts_with` is reflexive: the host /dev dev-binds over bwrap's own,
            // after it, so the later bind wins.
            ("a wholesale /dev grant", &[("/dev", Rw)], &["--dev-bind"]),
            // bwrap has no read-only device bind, and a read-only mount stops neither
            // writes nor ioctls: device access is what read_write buys, and only that.
            ("read-only under /dev", &[("/dev/dri", Ro)], &["--ro-bind"]),
            // Containment is component-wise, not a string prefix.
            (
                "a /dev-prefixed sibling",
                &[("/dev-tools", Rw), ("/development", Rw)],
                &["--bind", "--bind"],
            ),
            (
                "spaces and unicode in a path",
                &[(awkward, Rw), ("/usr", Ro)],
                &["--bind", "--ro-bind"],
            ),
            // ADR-0015 §6: bwrap's later-bind-wins renders the carve-outs read-only
            // inside the read-write store only if the parent is bound first.
            (
                "carve-outs after their read-write parent",
                &[
                    ("/repo/.git", Rw),
                    ("/repo/.git/config", Ro),
                    ("/repo/.git/hooks", Ro),
                ],
                &["--bind", "--ro-bind", "--ro-bind"],
            ),
            // A file binds as a dir does: the program serving an agent's tools, read-only
            // beside the read-write dir its socket is in.
            (
                "a file bound read-only beside a socket dir",
                &[
                    ("/home/u/.local/bin/afkd", Ro),
                    ("/tmp/afkd-tools-Xy12", Rw),
                    ("/usr", Ro),
                ],
                &["--ro-bind", "--bind", "--ro-bind"],
            ),
        ];
        for &(label, fs, flags) in cases {
            let plan = confiner()
                .confine(&resolved(fs))
                .expect("a policy that reaches no network confines");
            // The plan's whole mechanism is the argv prefix: no env reaches the child.
            assert!(plan.env.is_empty(), "{label}: {:?}", plan.env);
            // The host's usrmerge `--symlink` triples are the next test's business.
            let mut argv = Vec::new();
            let mut rest = plan.launcher.iter();
            while let Some(arg) = rest.next() {
                if arg == "--symlink" {
                    rest.nth(1);
                } else {
                    argv.push(arg.as_str());
                }
            }
            let mut expected = PREFIX.to_vec();
            for (flag, (path, _)) in flags.iter().zip(fs) {
                expected.extend([*flag, path, path]);
            }
            expected.push("--");
            assert_eq!(argv, expected, "{label}");
        }
    }

    #[test]
    fn a_network_list_goes_to_the_launcher_which_is_bound_after_every_grant() {
        let entry = |text: &str| afkd_sandbox::parse_network_entry(text).expect(text);
        let policy = ResolvedPolicy {
            network: Network::of(vec![
                vec![entry("localhost:*"), entry("api.anthropic.com:443")],
                vec![entry("localhost:5432")],
            ]),
            ..resolved(&[("/opt", FsMode::ReadWrite), ("/usr", FsMode::ReadOnly)])
        };
        let argv = launcher_for(&policy);
        let bwrap = argv.iter().position(|a| a == BWRAP).expect("bwrap runs");
        assert_eq!(
            argv[..bwrap],
            [
                AFKD,
                "jail-net",
                "--list",
                "api.anthropic.com:443",
                "localhost:*",
                "--list",
                "localhost:5432",
                "--",
            ],
            "{argv:?}"
        );
        assert!(!argv.contains(&"--unshare-net".to_owned()), "{argv:?}");
        let grants = argv
            .windows(3)
            .rposition(|w| w == ["--ro-bind", "/usr", "/usr"])
            .expect("the grant is bound");
        let own = argv
            .windows(3)
            .position(|w| w == ["--ro-bind", AFKD, AFKD])
            .expect("the launcher is bound for jail-connect");
        assert!(own > grants, "{argv:?}");
        // With no list there is nothing for jail-connect to reach, so no bind.
        let nothing = launcher_for(&resolved(&[("/usr", FsMode::ReadOnly)]));
        assert!(!nothing.iter().skip(1).any(|a| a == AFKD), "{nothing:?}");
    }

    /// A jail whose network lists `api.localhost:80` and `other.localhost:80`, and whose
    /// variables hold a proxy, as `afkd jail-net --nest` sets them for its child.
    fn jail() -> (JailNet, Network) {
        let entry = |text: &str| afkd_sandbox::parse_network_entry(text).expect(text);
        let network = Network::of(vec![vec![
            entry("api.localhost:80"),
            entry("other.localhost:80"),
        ]]);
        let vars = [
            (JAIL_NET_CONTROL, "7".to_owned()),
            (JAIL_NET, network.to_env_value()),
            ("AFKD_SANDBOX_PROXY", "http://127.0.0.1:4000".to_owned()),
            ("HTTP_PROXY", "http://127.0.0.1:4000".to_owned()),
            ("HOME", "/root".to_owned()),
        ];
        let jail = JailNet::learn(|name| {
            vars.iter()
                .find(|(var, _)| *var == name)
                .map(|(_, value)| value.clone())
        })
        .expect("a control socket")
        .expect("a network");
        (jail, network)
    }

    /// A policy with `network`, `/usr` read-only.
    fn listed(network: Network) -> ResolvedPolicy {
        ResolvedPolicy {
            network,
            ..resolved(&[("/usr", FsMode::ReadOnly)])
        }
    }

    #[test]
    fn a_child_spawn_with_the_jails_own_network_gets_bwrap_alone() {
        let (jail, network) = jail();
        let confiner = confiner().with_jail_net(jail);
        let policy = listed(network);
        let plan = confiner.confine(&policy).expect("a policy confines");
        // The ordinary plan, less its launcher and the network's arguments.
        let ordinary = confiner_plan(&policy);
        let at = ordinary
            .launcher
            .iter()
            .position(|arg| arg == BWRAP)
            .expect("bwrap runs");
        assert_eq!(
            plan.launcher,
            ordinary.launcher[at..],
            "{:?}",
            plan.launcher
        );
        assert_eq!(plan.launcher[0], BWRAP);
        assert!(
            plan.launcher
                .windows(3)
                .any(|w| w == ["--ro-bind", AFKD, AFKD]),
            "{:?}",
            plan.launcher
        );
        let names: Vec<&str> = plan.env.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "AFKD_JAIL_NET_CONTROL",
                "AFKD_JAIL_NET",
                "AFKD_SANDBOX_PROXY",
                "HTTP_PROXY"
            ]
        );
        assert_eq!(plan.env[0].1, "7");
        assert_eq!(plan.env[3].1, "http://127.0.0.1:4000");
    }

    /// The plan of a confiner with no jail for `policy`.
    fn confiner_plan(policy: &ResolvedPolicy) -> LaunchPlan {
        confiner().confine(policy).expect("a policy confines")
    }

    #[test]
    fn a_child_spawn_with_a_narrower_list_gets_a_launcher_and_the_jail_variables() {
        let (jail, network) = jail();
        let entry = |text: &str| afkd_sandbox::parse_network_entry(text).expect(text);
        let narrower = Network::of(
            network
                .lists
                .iter()
                .cloned()
                .chain([vec![entry("api.localhost:80")]])
                .collect(),
        );
        let policy = listed(narrower);
        let plan = confiner()
            .with_jail_net(jail)
            .confine(&policy)
            .expect("a policy confines");
        assert_eq!(plan.launcher, confiner_plan(&policy).launcher);
        assert_eq!(&plan.launcher[..2], [AFKD, "jail-net"]);
        let names: Vec<&str> = plan.env.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["AFKD_JAIL_NET_CONTROL", "AFKD_JAIL_NET"]);
    }

    #[test]
    fn a_child_spawn_that_reaches_nothing_keeps_the_ordinary_plan() {
        let (jail, _) = jail();
        let policy = resolved(&[("/usr", FsMode::ReadOnly)]);
        let plan = confiner()
            .with_jail_net(jail)
            .confine(&policy)
            .expect("a policy confines");
        assert_eq!(plan, confiner_plan(&policy));
        assert!(plan.env.is_empty(), "{:?}", plan.env);
    }

    #[test]
    fn a_confiner_with_no_jail_plans_as_ever() {
        let (_, network) = jail();
        let policy = listed(network.clone());
        let plan = confiner_plan(&policy);
        assert!(plan.env.is_empty(), "{:?}", plan.env);
        let mut head = vec![AFKD.to_owned(), "jail-net".to_owned()];
        head.extend(network.to_args());
        head.extend(["--".to_owned(), BWRAP.to_owned()]);
        assert_eq!(plan.launcher[..head.len()], head);
        assert_eq!(confiner(), confiner());
        assert_ne!(confiner(), confiner().with_jail_net(jail().0));
    }

    #[test]
    fn a_jail_child_with_a_list_nests_its_spawns() {
        let (_, network) = jail();
        let policy = listed(network);
        let plan = confiner()
            .confine_jail_child(&policy)
            .expect("a policy confines");
        assert_eq!(&plan.launcher[..3], [AFKD, "jail-net", "--nest"]);
        // Only the flag differs from the ordinary plan.
        let mut ordinary = confiner_plan(&policy).launcher;
        ordinary.insert(2, "--nest".to_owned());
        assert_eq!(plan.launcher, ordinary);
        assert!(plan.env.is_empty(), "{:?}", plan.env);
    }

    #[test]
    fn a_jail_child_that_reaches_nothing_is_launched_with_nest_too() {
        let policy = resolved(&[("/usr", FsMode::ReadOnly)]);
        let plan = confiner()
            .confine_jail_child(&policy)
            .expect("a policy confines");
        assert_eq!(&plan.launcher[..4], [AFKD, "jail-net", "--nest", "--"]);
        assert_eq!(plan.launcher[4], BWRAP);
    }

    #[test]
    fn a_jail_child_in_a_jail_of_the_same_network_gets_bwrap_alone() {
        let (jail, network) = jail();
        let policy = listed(network);
        let confiner = confiner().with_jail_net(jail);
        let plan = confiner
            .confine_jail_child(&policy)
            .expect("a policy confines");
        assert_eq!(plan, confiner.confine(&policy).expect("a policy confines"));
        assert_eq!(plan.launcher[0], BWRAP);
        assert!(!plan.launcher.iter().any(|arg| arg == "--nest"));
    }

    #[test]
    fn confine_gives_no_nest_flag() {
        let (_, network) = jail();
        for policy in [listed(network), resolved(&[("/usr", FsMode::ReadOnly)])] {
            assert!(
                !launcher_for(&policy).iter().any(|arg| arg == "--nest"),
                "{policy:?}"
            );
        }
    }

    #[test]
    fn a_jail_is_learned_from_its_variables() {
        let none = |_: &str| None;
        assert!(JailNet::learn(none).is_none());
        // No control socket, no jail, whatever else is set.
        assert!(
            JailNet::learn(|name| (name == JAIL_NET).then(|| "--list a:1".to_owned())).is_none()
        );

        let with = |net: Option<&'static str>| {
            move |name: &str| match name {
                n if n == JAIL_NET_CONTROL => Some("5".to_owned()),
                n if n == JAIL_NET => net.map(str::to_owned),
                _ => None,
            }
        };
        let err = JailNet::learn(with(Some("a.example")))
            .expect("a control socket")
            .expect_err("an entry before any list");
        assert!(err.to_string().contains("AFKD_JAIL_NET"), "{err}");
        assert!(JailNet::learn(with(None))
            .expect("a control socket")
            .is_err());

        let learned = JailNet::learn(with(Some("--list a.example:1")))
            .expect("a control socket")
            .expect("a network");
        assert_eq!(
            learned.env,
            [
                ("AFKD_JAIL_NET_CONTROL".to_owned(), "5".to_owned()),
                ("AFKD_JAIL_NET".to_owned(), "--list a.example:1".to_owned()),
            ]
        );
        // The debug form names the variables and not what they hold.
        let shown = format!("{:?}", jail().0);
        assert!(!shown.contains("4000"), "{shown}");
    }

    #[test]
    fn a_confiner_without_its_launcher_or_bwrap_fails_closed() {
        let own = "afkd cannot find its own binary, which starts every jail";
        let no_bwrap = "afkd cannot find bwrap on its PATH";
        for (launcher, bwrap, why) in [
            (None, Some(BWRAP), own),
            (None, None, own),
            (Some(AFKD), None, no_bwrap),
        ] {
            let (launcher, bwrap) = (launcher.map(PathBuf::from), bwrap.map(PathBuf::from));
            assert_eq!(
                BwrapConfiner::new(launcher, bwrap)
                    .confine(&resolved(&[("/usr", FsMode::ReadOnly)])),
                Err(ConfinementError::new(why))
            );
        }
    }

    #[test]
    fn mapped_images_keep_the_executable_files_still_there() {
        let maps = "\
55d0c8a00000-55d0c8a2c000 r--p 00000000 08:01 1310725                    /opt/afkd/afkd
55d0c8a2c000-55d0c8b9a000 r-xp 0002c000 08:01 1310725                    /opt/afkd/afkd
55d0c8b9a000-55d0c8c10000 r--p 0019a000 08:01 1310725                    /opt/afkd/afkd
55d0c9d1f000-55d0c9d40000 rw-p 00000000 00:00 0                          [heap]
7f2a1c000000-7f2a1c021000 rw-p 00000000 00:00 0
7f2a1c400000-7f2a1c428000 r--p 00000000 08:01 2097364                    /usr/lib/x86_64-linux-gnu/libc.so.6
7f2a1c428000-7f2a1c5bd000 r-xp 00028000 08:01 2097364                    /usr/lib/x86_64-linux-gnu/libc.so.6
7f2a1c7a0000-7f2a1c7a4000 r-xp 00000000 08:01 1049091                    /opt/my app/lib x.so
7f2a1c7b0000-7f2a1c7b2000 r-xp 00000000 00:00 0                          [vdso]
7f2a1c7c0000-7f2a1c7c4000 r-xp 00000000 00:01 4096                       /memfd:jit (deleted)
7f2a1c7d0000-7f2a1c7d4000 r-xs 00000000 00:01 4097                       memfd:doublemapped (deleted)
7f2a1c7e0000-7f2a1c7e4000 r-xp 00000000 08:01 1049092                    /tmp/gone.so (deleted)
7f2a1c7f0000-7f2a1c7f4000 r--p 00000000 08:01 1049093                    /usr/lib/locale/locale-archive
7ffd1d1f0000-7ffd1d211000 rw-p 00000000 00:00 0                          [stack]
";
        assert_eq!(
            mapped_images(maps),
            [
                "/opt/afkd/afkd",
                "/usr/lib/x86_64-linux-gnu/libc.so.6",
                "/opt/my app/lib x.so",
            ]
            .map(PathBuf::from),
        );
    }

    #[test]
    fn traced_images_per_loader_listing() {
        // (label, the probe's stdout, the images it gives or the refusal's message).
        type Case<'a> = (&'a str, &'a str, Result<Vec<PathBuf>, &'a str>);
        const GLIBC: &str = "\
\tlinux-vdso.so.1 (0x00007ffd5a7f6000)
\tlibselinux.so.1 => /lib/x86_64-linux-gnu/libselinux.so.1 (0x00007f9d4a3b0000)
\tlibcap.so.2 => /lib/x86_64-linux-gnu/libcap.so.2 (0x00007f9d4a3a0000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f9d4a000000)
\t/lib64/ld-linux-x86-64.so.2 (0x00007f9d4a41e000)
";
        let paths = |listed: &[&str]| listed.iter().map(PathBuf::from).collect::<Vec<_>>();
        let cases: [Case<'_>; 7] = [
            (
                "a glibc listing: the vDSO is no file, the loader is",
                GLIBC,
                Ok(paths(&[
                    "/lib/x86_64-linux-gnu/libselinux.so.1",
                    "/lib/x86_64-linux-gnu/libcap.so.2",
                    "/lib/x86_64-linux-gnu/libc.so.6",
                    "/lib64/ld-linux-x86-64.so.2",
                ])),
            ),
            (
                "a library by its absolute name, with a space in it",
                "\t/opt/my libs/libfoo.so.1 => /opt/my libs/libfoo.so.1 (0x00007f9d4a3b0000)\n",
                Ok(paths(&["/opt/my libs/libfoo.so.1"])),
            ),
            (
                "a library its loader cannot find",
                "\tlibcap.so.2 => not found\n\tlibc.so.6 => /lib/libc.so.6 (0x00007f)\n",
                Err("confinement failed: bwrap needs libcap.so.2, which its loader cannot find"),
            ),
            ("no output", "", Ok(Vec::new())),
            (
                "a static or untraced bwrap prints its version",
                "bubblewrap 0.11.0\n",
                Ok(Vec::new()),
            ),
            (
                "a version line among the listing is the program's own",
                "bubblewrap 0.11.0\n\tlibc.so.6 => /lib/libc.so.6 (0x00007f)\n",
                Ok(paths(&["/lib/libc.so.6"])),
            ),
            (
                "a vDSO alone",
                "\tlinux-vdso.so.1 (0x00007ffd5a7f6000)\n",
                Ok(Vec::new()),
            ),
        ];
        for (label, stdout, expected) in cases {
            assert_eq!(
                traced_images(stdout).map_err(|err| err.to_string()),
                expected.map_err(str::to_owned),
                "{label}"
            );
        }
    }

    #[test]
    fn a_library_traced_by_a_link_is_listed_by_its_resolved_path_too() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = dir.path().canonicalize().expect("the temp dir resolves");
        let lib = root.join("usr/lib");
        std::fs::create_dir_all(&lib).expect("the lib dir");
        let real = lib.join("libcap.so.2.78");
        let link = lib.join("libcap.so.2");
        std::fs::write(&real, b"").expect("the library");
        std::os::unix::fs::symlink("libcap.so.2.78", &link).expect("the link");

        let trace = format!(
            "\tlinux-vdso.so.1 (0x00007ffd5a7f6000)\n\tlibcap.so.2 => {} (0x00007f9d4a3a0000)\n",
            link.display()
        );
        let traced = traced_images(&trace).expect("a listing");
        assert_eq!(traced, std::slice::from_ref(&link));

        let images = with_resolved_paths(traced.into_iter().collect()).expect("both resolve");
        assert_eq!(images, [link, real]);
    }

    #[test]
    fn a_path_that_does_not_resolve_fails_the_listing_naming_it() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let missing = dir.path().join("libgone.so.1");
        let err = with_resolved_paths(BTreeSet::from([missing.clone()]))
            .expect_err("a missing image cannot be bound");
        let message = err.to_string();
        assert!(
            message.contains(&missing.display().to_string()),
            "the error names the path: {message}"
        );
    }

    #[test]
    fn confiners_with_the_same_paths_are_equal_whether_or_not_they_resolved_their_images() {
        let (resolved, unresolved) = (confiner(), confiner());
        resolved
            .images
            .set(Ok(vec![PathBuf::from(AFKD)]))
            .expect("the images are not yet resolved");
        assert_eq!(resolved, unresolved);
        assert_eq!(resolved.clone(), unresolved);
        assert_ne!(
            resolved,
            BwrapConfiner::new(Some(PathBuf::from(AFKD)), None)
        );
    }

    #[test]
    fn jail_images_fail_closed_without_a_launcher_or_bwrap_and_the_failure_is_kept() {
        for (launcher, bwrap, why) in [
            (None, Some(BWRAP), NO_LAUNCHER),
            (Some(AFKD), None, NO_BWRAP),
        ] {
            let confiner =
                BwrapConfiner::new(launcher.map(PathBuf::from), bwrap.map(PathBuf::from));
            let expected = Err(ConfinementError::new(why));
            assert_eq!(confiner.jail_images(), expected);
            assert_eq!(
                confiner.jail_images(),
                expected,
                "kept for the confiner's life"
            );
        }
        // A bwrap that cannot be run is an error naming it, and it is kept too.
        let confiner = confiner();
        let first = confiner.jail_images().expect_err("no such bwrap");
        assert!(first.to_string().contains(BWRAP), "{first}");
        assert_eq!(confiner.jail_images(), Err(first));
    }

    #[test]
    fn usrmerge_symlink_per_host_link() {
        use FsMode::{ReadOnly as Ro, ReadWrite as Rw};
        // (host entry name, its verbatim readlink target, the policy fs, the
        // `(target, /<name>)` to emit). `--symlink` mounts nothing, so these rows are
        // about never creating a dangling or misleading link, and staying
        // conservative when the destination is writable or volatile.
        type Case<'a> = (
            &'a str,
            &'a str,
            Vec<(&'a str, FsMode)>,
            Option<(&'a str, &'a str)>,
        );
        let usr = [("/usr", Ro)];
        let cases: Vec<Case<'_>> = vec![
            // The real merged-host form, relative, emitted verbatim.
            (
                "bin",
                "usr/bin",
                vec![("/usr", Ro), ("/etc/ssl", Ro)],
                Some(("usr/bin", "/bin")),
            ),
            ("bin", "/usr/bin", usr.to_vec(), Some(("/usr/bin", "/bin"))),
            // A writable destination could expose host state through a convenience link.
            ("bin", "usr/bin", vec![("/usr", Rw)], None),
            // Volatile/private mounts, each with a RO ancestor bound so only the
            // volatile guard can refuse it.
            ("link", "/proc/x", vec![("/proc", Ro)], None),
            ("link", "/dev/x", vec![("/dev", Ro)], None),
            ("link", "/sys/x", vec![("/sys", Ro)], None),
            ("link", "/run/x", vec![("/run", Ro)], None),
            ("link", "/tmp/x", vec![("/tmp", Ro)], None),
            // An explicit bind of the name is the policy's decision; never shadow it.
            ("bin", "usr/bin", vec![("/usr", Ro), ("/bin", Ro)], None),
            // Bound by nothing: it would dangle.
            ("foo", "opt/bar", usr.to_vec(), None),
            // The most-specific covering grant is a sealed island in a writable store.
            (
                "s",
                "store/sealed/x",
                vec![("/store", Rw), ("/store/sealed", Ro)],
                None,
            ),
            (
                "bin",
                "usr/bin",
                vec![("/usr", Ro), ("/usr/local", Ro)],
                Some(("usr/bin", "/bin")),
            ),
            // The nearest grant decides, not the outermost: a writable carve-out.
            (
                "bin",
                "usr/local/bin",
                vec![("/usr", Ro), ("/usr/local", Rw)],
                None,
            ),
            ("u", "usr", usr.to_vec(), Some(("usr", "/u"))),
            // `..` is folded before reasoning, so lexical `starts_with` is not fooled
            // into the RO root, past the volatile guard, or out of a RW region.
            ("bin", "usr/../etc/shadow", usr.to_vec(), None),
            ("bin", "usr/../tmp/x", usr.to_vec(), None),
            (
                "bin",
                "usr/../etc/x",
                vec![("/usr", Ro), ("/etc", Rw)],
                None,
            ),
            // `.` folds away; the target still emits verbatim.
            (
                "bin",
                "./usr/./bin",
                usr.to_vec(),
                Some(("./usr/./bin", "/bin")),
            ),
            // A `..` above root escapes the filesystem, even when it lands back on a
            // bound path.
            ("bin", "../usr/bin", usr.to_vec(), None),
            // Recreating /bin would orphan the real /bin/foo mountpoint.
            ("bin", "usr/bin", vec![("/bin/foo", Rw), ("/usr", Ro)], None),
        ];
        for (name, target, fs, expected) in cases {
            let got = usrmerge_symlink(OsStr::new(name), Path::new(target), &fs_map(&fs));
            let expected = expected.map(|(t, l)| (PathBuf::from(t), PathBuf::from(l)));
            assert_eq!(got, expected, "/{name} -> {target} over {fs:?}");
        }
    }

    #[test]
    fn a_read_only_bind_behind_a_recreated_link_is_left_to_the_link() {
        use FsMode::{ReadOnly as Ro, ReadWrite as Rw};
        // (policy fs, what is bound, whether /lib64 is recreated)
        type Case<'a> = (Vec<(&'a str, FsMode)>, Vec<(&'a str, FsMode)>, bool);
        let links = |pairs: &[(&str, &str)]| -> Vec<(OsString, PathBuf)> {
            pairs
                .iter()
                .map(|(name, target)| (OsString::from(name), PathBuf::from(target)))
                .collect()
        };
        let entries = |pairs: &[(&str, FsMode)]| -> Vec<(PathBuf, FsMode)> {
            pairs.iter().map(|(p, m)| (PathBuf::from(p), *m)).collect()
        };
        let merged = links(&[("lib64", "usr/lib64"), ("bin", "usr/bin")]);
        let loader = "/lib64/ld-linux-x86-64.so.2";

        let cases: Vec<Case<'_>> = vec![
            // A jail child granted /usr: the loader is reached through the link, which a
            // sandbox nested in the jail then finds and recreates too.
            (
                vec![("/etc", Ro), (loader, Ro), ("/usr", Ro)],
                vec![("/etc", Ro), ("/usr", Ro)],
                true,
            ),
            // No /usr: nothing recreates /lib64, so the loader stays bound where it is.
            (vec![(loader, Ro)], vec![(loader, Ro)], false),
            // A writable entry under the link is the policy's decision: everything stays.
            (
                vec![("/lib64/x", Rw), ("/usr", Ro)],
                vec![("/lib64/x", Rw), ("/usr", Ro)],
                false,
            ),
            // So is an explicit bind of the link's own name.
            (
                vec![("/lib64", Ro), ("/usr", Ro)],
                vec![("/lib64", Ro), ("/usr", Ro)],
                false,
            ),
            // Reached only through a writable carve-out: not a read-only root, so kept.
            (
                vec![(loader, Ro), ("/usr", Ro), ("/usr/lib64", Rw)],
                vec![(loader, Ro), ("/usr", Ro), ("/usr/lib64", Rw)],
                false,
            ),
        ];
        for (fs, bound, recreated) in cases {
            let got = without_paths_behind_links(&entries(&fs), &merged);
            assert_eq!(got, entries(&bound), "{fs:?}");
            let map: BTreeMap<PathBuf, FsMode> = got.into_iter().collect();
            let lib64 = (PathBuf::from("usr/lib64"), PathBuf::from("/lib64"));
            assert_eq!(
                usrmerge_links(&map, &merged).contains(&lib64),
                recreated,
                "{fs:?}"
            );
        }

        // A host with no top-level links changes nothing.
        let fs = entries(&[(loader, Ro), ("/usr", Ro)]);
        assert_eq!(without_paths_behind_links(&fs, &[]), fs);
    }

    #[test]
    fn a_hidden_working_dir_is_an_empty_unwritable_dir_after_the_binds() {
        use FsMode::ReadOnly as Ro;
        let (_, network) = jail();
        let awkward = "/home/åsa/Мой проект";
        // (label, policy, the hidden dir the plan must make, or none).
        let cases: Vec<(&str, ResolvedPolicy, Option<&str>)> = vec![
            (
                "a path of spaces and unicode beside /usr",
                ResolvedPolicy {
                    hidden_working_dir: Some(PathBuf::from(awkward)),
                    ..resolved(&[("/usr", Ro)])
                },
                Some(awkward),
            ),
            // The grant's parents make `/home/u` themselves, so `--dir` alone would leave it
            // as they made it: the window and its chmod come after that bind.
            (
                "a grant below it",
                ResolvedPolicy {
                    hidden_working_dir: Some(PathBuf::from("/home/u")),
                    ..resolved(&[("/home/u/x/cache", Ro), ("/usr", Ro)])
                },
                Some("/home/u"),
            ),
            (
                "a network list, whose launcher is bound last",
                ResolvedPolicy {
                    hidden_working_dir: Some(PathBuf::from("/home/u")),
                    ..listed(network)
                },
                Some("/home/u"),
            ),
            ("no hidden dir", resolved(&[("/usr", Ro)]), None),
        ];
        for (label, policy, hidden) in cases {
            let argv = launcher_for(&policy);
            let at = |wanted: &[&str]| argv.windows(wanted.len()).position(|w| w == wanted);
            let Some(dir) = hidden else {
                assert!(
                    !argv.iter().any(|a| a == "--dir" || a == "--chmod"),
                    "{label}: {argv:?}"
                );
                continue;
            };
            let window = at(&["--perms", "0555", "--dir", dir])
                .unwrap_or_else(|| panic!("{label}: no window in {argv:?}"));
            let last_bind = argv
                .iter()
                .rposition(|a| matches!(a.as_str(), "--bind" | "--ro-bind" | "--dev-bind"))
                .expect("a grant is bound");
            assert!(window > last_bind + 2, "{label}: {argv:?}");
            assert_eq!(
                at(&["--chmod", "0555", dir]),
                Some(window + 4),
                "{label}: {argv:?}"
            );
            let terminator = argv.iter().rposition(|a| a == "--").expect("terminator");
            assert!(window + 6 < terminator, "{label}: {argv:?}");
            if let Some(symlink) = argv.iter().position(|a| a == "--symlink") {
                assert!(window + 6 < symlink, "{label}: {argv:?}");
            }
        }
    }

    #[test]
    fn launcher_recreates_host_usrmerge_links_after_the_usr_bind() {
        // The end-to-end argv shape on THIS host: a `/usr`+`/etc/ssl` read-only
        // policy (the shipped default). For every top-level host entry that IS a
        // symlink whose target the pure predicate accepts under the RO `/usr`, the
        // launcher must emit the matching `--symlink TARGET /<name>` AFTER the
        // `--ro-bind /usr /usr` and BEFORE the trailing `--`. We assert by querying
        // the same host facts the code reads (read_dir + read_link), so the test is
        // deterministic on any host: merged ⇒ links present; non-merged ⇒ none, and
        // the predicate yields nothing so we assert nothing.
        let fs = fs_map(&[("/etc/ssl", FsMode::ReadOnly), ("/usr", FsMode::ReadOnly)]);
        let policy = ResolvedPolicy {
            network: Network::default(),
            fs: fs.iter().map(|(p, m)| (p.clone(), *m)).collect(),
            hidden_working_dir: None,
            env: Vec::new(),
            memory: None,
            swap: None,
        };
        let argv = launcher_for(&policy);

        let usr_bind = argv
            .windows(3)
            .position(|w| w == ["--ro-bind", "/usr", "/usr"])
            .expect("/usr is bound read-only");
        // bwrap's own `--`, the last one; the first ends the launcher's network.
        let terminator = argv.iter().rposition(|a| a == "--").expect("terminator");

        // Mirror the shell: for each host top-level symlink, run the pure predicate.
        let mut expected_any = false;
        let mut recreated = Vec::new();
        if let Ok(rd) = std::fs::read_dir("/") {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let path = Path::new("/").join(&name);
                let is_link =
                    std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink());
                if !is_link {
                    continue;
                }
                let Ok(target) = std::fs::read_link(&path) else {
                    continue;
                };
                if let Some((tgt, link)) = usrmerge_symlink(&name, &target, &fs) {
                    expected_any = true;
                    let trip = [
                        "--symlink".to_owned(),
                        tgt.to_string_lossy().into_owned(),
                        link.to_string_lossy().into_owned(),
                    ];
                    let at = argv
                        .windows(3)
                        .position(|w| w == trip)
                        .unwrap_or_else(|| panic!("missing {trip:?} in {argv:?}"));
                    assert!(
                        at > usr_bind,
                        "the --symlink must follow the --ro-bind /usr so the link \
                         layers over the bound tree: {argv:?}"
                    );
                    assert!(at < terminator, "the --symlink must precede `--`");
                    recreated.push(link);
                }
            }
        }
        // A working dir under a recreated link is already reached through the read-only
        // root the link points at, and a real dir there would make the `--symlink` fail: no
        // window, and the link stays.
        for link in &recreated {
            let hidden = link.join("x");
            let argv = launcher_for(&ResolvedPolicy {
                hidden_working_dir: Some(hidden),
                ..policy.clone()
            });
            assert!(
                !argv.iter().any(|a| a == "--dir" || a == "--chmod"),
                "{link:?}: {argv:?}"
            );
            assert!(
                argv.iter()
                    .any(|a| a == link.to_str().expect("a utf-8 link")),
                "{link:?}: {argv:?}"
            );
        }
        // On a merged host we expect at least /bin to be a link
        // into /usr, so SOMETHING was emitted; on a non-merged host the predicate
        // yields nothing and we assert nothing was wrongly emitted.
        if expected_any {
            assert!(
                argv.iter().any(|a| a == "--symlink"),
                "merged host: expected at least one reconstructed --symlink"
            );
        } else {
            assert!(
                !argv.iter().any(|a| a == "--symlink"),
                "non-merged host: no --symlink should be emitted"
            );
        }
    }
}
