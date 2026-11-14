//! afkd's bubblewrap confinement backend: the real [`afkd_sandbox::Confiner`] for Linux,
//! and the only place the tool name `bwrap` appears. It translates an already composed and
//! validated [`ResolvedPolicy`] into an argv prefix the spawn chokepoint prepends: afkd's own
//! network launcher, `afkd sandbox-net`, which raises the network walls (ADR-0084), then
//! `bwrap` for the filesystem and the process tree, by the absolute path the daemon found it
//! at. The meet, the structural dirs and key validation all happened in `afkd-sandbox`.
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
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use afkd_sandbox::{ConfinementError, Confiner, FsMode, LaunchPlan, ResolvedPolicy, NET_LAUNCHER};

/// The bwrap confinement backend: the afkd binary that launches a sandbox's network walls
/// and the `bwrap` it starts, and nothing else, so one instance is shared across the
/// spawning threads.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BwrapConfiner {
    /// The afkd binary run as `afkd sandbox-net`, or `None` when it could not be found, in
    /// which case every sandbox fails closed.
    launcher: Option<PathBuf>,
    /// The absolute path of `bwrap`, or `None` when it could not be found, in which case
    /// every sandbox fails closed. By path, since the launcher runs with the sandbox's
    /// environment, which may hold no `PATH` to find it by.
    bwrap: Option<PathBuf>,
}

impl BwrapConfiner {
    /// A confiner whose sandboxes start through `launcher`, the afkd binary, which a sandbox
    /// with a network list also gets bound read-only, for `afkd sandbox-connect`, and then
    /// through `bwrap`, an absolute path.
    #[must_use]
    pub fn new(launcher: Option<PathBuf>, bwrap: Option<PathBuf>) -> Self {
        Self { launcher, bwrap }
    }
}

impl Confiner for BwrapConfiner {
    /// Translates the already composed `policy` into its `bwrap` argv prefix:
    ///
    /// | composed input | argv |
    /// |---|---|
    /// | always | `<afkd> sandbox-net`, the network's lists as `--list ENTRY…`, then `--` |
    /// | always | `<bwrap> --die-with-parent --unshare-pid --proc /proc --dev /dev` |
    /// | `fs (P, ReadOnly)` | `--ro-bind P P` |
    /// | `fs (P, ReadWrite)` | `--bind P P`, or `--dev-bind P P` at or under `/dev` |
    /// | a network list | `--ro-bind <afkd> <afkd>`, after every grant, so none hides it |
    /// | each host usrmerge symlink over a bound read-only root | `--symlink TARGET /<name>` |
    /// | always | `--` |
    ///
    /// `<afkd>` and `<bwrap>` are the paths the confiner was given. Deny by default: nothing is
    /// bound that is not an `fs` entry, and the sandbox has no network of its own; the
    /// launcher's walls decide what it reaches.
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
        // - `--proc /proc` and `--dev /dev` are private and minimal, so deny-by-default holds,
        //   and mandatory: without `/dev/null` even the chokepoint's null stdin fails.
        let Some(launcher) = &self.launcher else {
            return Err(ConfinementError::new(
                "afkd cannot find its own binary, which starts every sandbox",
            ));
        };
        let Some(bwrap) = &self.bwrap else {
            return Err(ConfinementError::new("afkd cannot find bwrap on its PATH"));
        };
        let launcher = launcher.to_string_lossy().into_owned();
        let mut argv: Vec<String> = vec![launcher.clone(), NET_LAUNCHER.to_owned()];
        argv.extend(policy.network.to_args());
        argv.extend(["--".to_owned(), bwrap.to_string_lossy().into_owned()]);
        argv.extend(
            [
                "--die-with-parent",
                "--unshare-pid",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
            ]
            .map(str::to_owned),
        );

        // The composed `fs` is the whole grant, structural dirs included.
        for (path, mode) in &policy.fs {
            let p = path.to_string_lossy().into_owned();
            argv.push(bind_flag(path, *mode).to_owned());
            argv.push(p.clone());
            argv.push(p);
        }

        // `sandbox-connect` for a confined `ssh`, bound after every grant so a read-write one
        // above it neither hides nor opens it.
        if !policy.network.reaches_nothing() {
            argv.extend(["--ro-bind".to_owned(), launcher.clone(), launcher]);
        }

        // After the binds, since bwrap applies argv in order and a link's target must be
        // bound first. Additive and fail-tolerant.
        let fs_map: BTreeMap<PathBuf, FsMode> = policy.fs.iter().cloned().collect();
        for (target, link) in usrmerge_links(&fs_map) {
            argv.push("--symlink".to_owned());
            argv.push(target.to_string_lossy().into_owned());
            argv.push(link.to_string_lossy().into_owned());
        }

        // Everything after `--` is the program the chokepoint appends.
        argv.push("--".to_owned());
        Ok(LaunchPlan {
            launcher: argv,
            env: Vec::new(),
        })
    }
}

/// Probes the host's top level once and collects the `(target, link)` pairs to recreate
/// with `bwrap --symlink`: the thin, fail-tolerant shell around [`usrmerge_symlink`].
/// Every error is skipped, since a missing convenience link must never fail a spawn or
/// alter a bind.
fn usrmerge_links(fs: &BTreeMap<PathBuf, FsMode>) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let Ok(read_dir) = std::fs::read_dir("/") else {
        return out;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let host_path = Path::new("/").join(&name);
        let is_symlink =
            std::fs::symlink_metadata(&host_path).is_ok_and(|m| m.file_type().is_symlink());
        if !is_symlink {
            continue;
        }
        // The target verbatim, keeping a relative form such as `usr/bin`.
        let Ok(target) = std::fs::read_link(&host_path) else {
            continue;
        };
        if let Some(emission) = usrmerge_symlink(&name, &target, fs) {
            out.push(emission);
        }
    }
    out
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
    const VOLATILE: [&str; 5] = ["/proc", "/dev", "/sys", "/run", "/tmp"];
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

    // (3) Never into bwrap's own synthesized or transient trees.
    if VOLATILE.iter().any(|v| resolved.starts_with(v)) {
        return None;
    }

    // The longest covering grant: a target under a read-write root, or under a read-only
    // carve-out inside a read-write store, is not safe.
    let covering = fs
        .iter()
        .filter(|(p, _)| resolved.starts_with(p))
        .max_by_key(|(p, _)| p.components().count());

    match covering {
        // A read-only grant with no read-write ancestor: a root, not a sealed island.
        Some((p, FsMode::ReadOnly))
            if !fs
                .iter()
                .any(|(q, mode)| *mode == FsMode::ReadWrite && q != p && p.starts_with(q)) =>
        {
            Some((target.to_path_buf(), link))
        }
        // Conservatively skip everything else.
        _ => None,
    }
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
        // down and makes the `/proc` mount private, then bwrap's own minimal /proc and /dev.
        const PREFIX: [&str; 10] = [
            AFKD,
            "sandbox-net",
            "--",
            BWRAP,
            "--die-with-parent",
            "--unshare-pid",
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
                "sandbox-net",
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
            .expect("the launcher is bound for sandbox-connect");
        assert!(own > grants, "{argv:?}");
        // With no list there is nothing for sandbox-connect to reach, so no bind.
        let nothing = launcher_for(&resolved(&[("/usr", FsMode::ReadOnly)]));
        assert!(!nothing.iter().skip(1).any(|a| a == AFKD), "{nothing:?}");
    }

    #[test]
    fn a_confiner_without_its_launcher_or_bwrap_fails_closed() {
        let own = "afkd cannot find its own binary, which starts every sandbox";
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
                }
            }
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
