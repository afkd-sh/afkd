//! afkd **bwrap** confinement backend (ADR-0011 §6, mechanism layer).
//!
//! The real [`afkd_sandbox::Confiner`] for Linux, backed by
//! [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`). It is the
//! **first and only** place the tool name `bwrap` appears: the core (`config`,
//! `engine`) carries an opaque `afkd_engine::sandbox::SandboxStack`; the
//! vendor-blind `afkd-sandbox` algebra validates + composes it into a
//! [`ResolvedPolicy`]; this crate is the mechanism backend that turns that
//! **already-composed, already-validated** policy into a concrete isolation
//! launcher (ADR-0011 §6/§7).
//!
//! ## Mechanism: ResolvedPolicy → launch plan (one narrow host probe)
//!
//! [`BwrapConfiner::confine`] contains **no composition logic and no lattice**
//! (ADR-0011 §6): the meet, the structural-dir forcing (§4.3), and all intent-key
//! validation already happened in `afkd-sandbox::compose`. This crate only
//! **translates** the canonical [`ResolvedPolicy`] into a `bwrap` **argv prefix**
//! (the [`LaunchPlan::launcher`]) — mostly plain string assembly:
//!
//! - [`ResolvedPolicy::network`] → `--unshare-net` for [`NetworkMode::None`] /
//!   [`NetworkMode::Loopback`]; nothing for [`NetworkMode::Host`].
//! - [`ResolvedPolicy::fs`] entries → `--ro-bind P P` ([`FsMode::ReadOnly`]) /
//!   `--bind P P` ([`FsMode::ReadWrite`]) / `--dev-bind P P` ([`FsMode::ReadWrite`]
//!   at or under `/dev`, so a granted node still opens as a device — see
//!   `bind_flag`). The structural dirs are **already in `fs`** (forced read-write
//!   by compose, §4.3), so this crate takes **no `SpawnDirs`** and reads **no
//!   `SettingsTree`**.
//!
//! ## The one host probe: usrmerge symlink reconstruction
//!
//! It is **not** quite pure: it makes ONE narrow, read-only host probe. On a
//! merged-/usr host (essentially all current Linux: `/bin /lib /lib64 /sbin` are
//! symlinks into `/usr`), binding `/usr` does **not** recreate those top-level
//! links, so a `read_only "/usr"` policy leaves the child with no `/bin/sh` and no
//! dynamic loader (`/lib64/ld-linux-*.so`) — every dynamically-linked exec aborts
//! with "No such file or directory" (the shipped default policy would be unusable
//! out of the box). So after the binds the backend reads the host's **own**
//! top-level symlinks (a depth-1 `read_dir("/")` + `read_link`) and re-emits them
//! over the bound paths with `bwrap --symlink`. This is **legitimate at the backend
//! layer**: this crate is the one place allowed to know host layout (ADR-0015
//! §5/§6); the vendor-blind algebra above stays pure. The probe is confined to a
//! thin, **fail-tolerant** shell (`usrmerge_links`) around a **pure** predicate
//! (`usrmerge_symlink`, table-tested with no I/O): any probe error is skipped and
//! never fails the spawn nor alters a policy bind, and `--symlink` mounts nothing —
//! a recreated link resolves only into a tree an explicit bind already exposed, at
//! that bind's mode, so it **cannot widen** access (ADR-0011 §5, fail-closed).
//!
//! It does **not** spawn `bwrap`; the single spawn chokepoint
//! ([`afkd_system::ChildProcessGroups`]) prepends the prefix and execs. So this
//! backend produces **data** and needs **no** `afkd-system` edge: it depends
//! only on `afkd-sandbox` (the [`Confiner`] port + [`ResolvedPolicy`] +
//! [`NetworkMode`]/[`FsMode`] + the re-exported [`LaunchPlan`]/[`ConfinementError`]).
//! The crate DAG is `engine ◀ afkd-sandbox ◀ bwrap` — bwrap names **no**
//! `config` dependency (it no longer parses a tree).
//!
//! Because construction is (mostly) string assembly, the unit tests build a
//! [`ResolvedPolicy`] directly and assert the produced argv **without executing
//! `bwrap`** — `bwrap` need not even be installed to build or test this crate. The
//! one host probe is split into a **pure** predicate (`usrmerge_symlink`) that is
//! table-tested directly and a thin shell (`usrmerge_links`) wired through the
//! argv test. The live confinement test (actually exec'ing `bwrap`) lives in
//! `afkd-app`.
//!
//! [`afkd_system::ChildProcessGroups`]: https://docs.rs/afkd-system

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use afkd_sandbox::{ConfinementError, Confiner, FsMode, LaunchPlan, NetworkMode, ResolvedPolicy};

/// The `bwrap` program this backend prepends as the isolation launcher. Lives in
/// this vendor crate alone — the core never spells it (ADR-0011 §6/§8).
const BWRAP: &str = "bwrap";

/// The bwrap confinement backend (ADR-0011 §6): the real
/// [`afkd_sandbox::Confiner`] for Linux.
///
/// Stateless — it translates each [`ResolvedPolicy`] to its argv on demand, so one
/// instance is freely shared (`Send + Sync`) across the spawning threads, exactly
/// as the port requires. The wiring layer (`afkd-app`) installs it as the
/// chokepoint's confiner on Linux where `bwrap` is available.
#[derive(Debug, Default, Clone, Copy)]
pub struct BwrapConfiner;

impl Confiner for BwrapConfiner {
    /// Translate the already-composed `policy` into its `bwrap` argv-prefix
    /// [`LaunchPlan`] (ADR-0011 §6/§7).
    ///
    /// The mapping (each documented at its push site):
    ///
    /// | composed input | `bwrap` argv |
    /// |---|---|
    /// | always | `bwrap --die-with-parent` |
    /// | always | `--unshare-pid` |
    /// | always | `--proc /proc --dev /dev` |
    /// | `network None` / `Loopback` | `--unshare-net` |
    /// | `network Host` | *(nothing — net not unshared)* |
    /// | `fs (P, ReadOnly)` | `--ro-bind P P` |
    /// | `fs (P, ReadWrite)` | `--bind P P` |
    /// | `fs (P, ReadWrite)` with `P` at or under `/dev` | `--dev-bind P P` |
    /// | each host top-level usrmerge symlink over a bound RO root | `--symlink TARGET /<name>` |
    /// | always (terminator) | `--` |
    ///
    /// The device row is `bind_flag`'s doing and its rationale lives there: a plain
    /// `--bind` inside the synthesized `/dev` is remounted `nodev`, so a granted
    /// node arrives as a file nothing can open.
    ///
    /// Deny-by-default (ADR-0011 §4.2): nothing is bound that is not an `fs` entry,
    /// so a path absent from the composed grant is invisible to the child. The
    /// structural dirs (working dir + granted dirs) are already in `fs`, forced
    /// read-write by `afkd-sandbox::compose` (§4.3) — this backend binds whatever
    /// `fs` says, never re-deriving them. After the binds it re-creates the host's
    /// own top-level usrmerge symlinks over the bound paths (the single host probe;
    /// see `usrmerge_links`/`usrmerge_symlink` and the crate docs) so a
    /// `/usr`-only policy can exec on a merged-/usr host. The trailing `--` ends
    /// `bwrap`'s own options so the chokepoint's appended `program ++ args` is never
    /// mis-parsed.
    ///
    /// ## Why the pid namespace is always unshared (ADR-0011 §4.4 amendment)
    ///
    /// `--unshare-pid` is **mechanism, not policy**: no DSL key, no axis, no
    /// `ResolvedPolicy` field, no opt-out — exactly like `--die-with-parent` and the
    /// mandatory `/proc`+`/dev`. It buys two things `--die-with-parent` alone cannot:
    ///
    /// - **The whole tree dies with the step.** `--die-with-parent` is a single
    ///   `prctl(PR_SET_PDEATHSIG, SIGKILL)` on the process `bwrap` is about to exec,
    ///   and PDEATHSIG is **not** inherited across a fork — so on its own it reaches
    ///   bwrap's own child and nothing below it, and a backgrounded/`setsid`'d
    ///   grandchild simply reparents to the nearest subreaper and outlives the run.
    ///   With the pid namespace, bwrap forks inside it: the parent becomes **pid 1**
    ///   (it takes the PDEATHSIG against the outer monitor) and the command runs as
    ///   pid 2. When the command exits the monitor exits, pid 1 is SIGKILLed, and the
    ///   kernel then kills **every** remaining process in the namespace.
    /// - **A genuinely private `/proc`.** bubblewrap's `--proc` mount branches on the
    ///   pid namespace: while it is shared it **bind-mounts the host's procfs**, so a
    ///   confined step could enumerate, inspect and (as the same uid) signal every
    ///   process on the box. It is the unshared pid namespace that makes the mount a
    ///   fresh, private `proc` listing only the sandbox's own processes.
    ///
    /// The cost is that pids inside a sandbox are **namespace-local** and every spawn
    /// gets its own namespace, so a pid recorded in one step means nothing in another.
    ///
    /// ## Why `/proc` and `/dev` are always provided (ADR-0011 §4.2)
    ///
    /// `--proc /proc` mounts a `proc` and `--dev /dev` a minimal `devtmpfs` (just
    /// `/dev/null`, `/dev/zero`, `/dev/random`, the tty, …) inside the sandbox.
    /// Neither is policy-declared: `--dev` is synthesized by `bwrap` unconditionally,
    /// and `--proc` is a fresh, private instance **because** the sandbox unshares the
    /// pid namespace (see above — without that it would be the host's procfs), so
    /// neither weakens deny-by-default: the child sees its *own* `/proc`, not the
    /// host's processes. They are nonetheless mandatory for a **usable** sandbox:
    /// without `/dev/null` even stdio redirection (`> /dev/null`, and the chokepoint's
    /// own `Stdio::null()` on stdin) fails with "No such file or directory", and most
    /// runtimes/tools read `/proc`. The live confinement test proved a process that
    /// redirects to `/dev/null` cannot run without `--dev /dev`; these two lines are
    /// the minimal fix, kept narrow on purpose.
    ///
    /// # Errors
    ///
    /// Infallible for v1 (a composed policy always translates to a `bwrap` argv).
    /// The fallible signature is the §5 contract: a future bwrap limitation it
    /// cannot honor returns [`ConfinementError`] and the chokepoint fails the spawn
    /// **closed**, never a silent under-confinement. The plan carries no env
    /// additions: the argv prefix is the whole mechanism.
    fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
        Ok(LaunchPlan {
            launcher: to_launcher(policy),
            env: Vec::new(),
        })
    }
}

/// Assemble the `bwrap` argv prefix for an already-composed [`ResolvedPolicy`].
fn to_launcher(policy: &ResolvedPolicy) -> Vec<String> {
    // The always-present prefix, in documented order:
    // - `--die-with-parent` is one `prctl(PR_SET_PDEATHSIG, SIGKILL)` on the process
    //   bwrap execs. PDEATHSIG is NOT inherited across a fork, so on its own it ties
    //   only bwrap's own child to us — anything that child backgrounds, daemonizes or
    //   `setsid`s survives us.
    // - `--unshare-pid` is what makes the WHOLE tree die with the step: bwrap forks
    //   into the new namespace, the parent becomes pid 1 (carrying the PDEATHSIG
    //   above) and the command runs as pid 2; when the command exits the monitor
    //   exits, pid 1 is killed, and the kernel tears down every process left in the
    //   namespace. It is also what makes the `--proc` mount below *private*:
    //   bubblewrap bind-mounts the HOST's procfs while the pid namespace is shared.
    //   Mechanism, not policy — no DSL key, no axis, no opt-out (ADR-0011 §4.4
    //   amendment). The cost is that pids inside a sandbox are namespace-local.
    // - `--proc /proc` + `--dev /dev` give the child a **private, minimal** `/proc`
    //   and `/dev` (ADR-0011 §4.2): `/dev` synthesized by bwrap and `/proc` private by
    //   virtue of the pid namespace, NOT host bind-mounts, so deny-by-default holds
    //   (the child sees its own proc/dev, not the host's). Mandatory for a *usable*
    //   sandbox: without `/dev/null`, stdio redirection — including the chokepoint's
    //   own null stdin — fails, and most tooling reads `/proc`. Proven necessary by
    //   the live test; kept to these two mounts only.
    let mut argv: Vec<String> = vec![
        BWRAP.to_string(),
        "--die-with-parent".to_string(),
        "--unshare-pid".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
    ];

    // Network (ADR-0011 §4.1): `None`/`Loopback` unshare the net namespace;
    // `Host` deliberately does not, leaving full host network. `Loopback`'s relay
    // plumbing is deferred (ADR-0008 §12), so for v1 it is namespace isolation —
    // the same flag as `None`.
    if unshares_net(policy.network) {
        argv.push("--unshare-net".to_string());
    }

    // Filesystem, deny-by-default (ADR-0011 §4.2). The composed `fs` is the whole
    // grant (sorted, one entry per visible path), already including the structural
    // dirs forced read-write (§4.3): read-only entries are visible but not
    // writable; read-write entries are writable. The flag is `bind_flag`'s call —
    // the one place a read-write grant under `/dev` becomes a *device* bind.
    for (path, mode) in &policy.fs {
        let p = path.to_string_lossy().into_owned();
        argv.push(bind_flag(path, *mode).to_string());
        argv.push(p.clone());
        argv.push(p);
    }

    // usrmerge reconstruction (host probe — see crate docs). AFTER the binds: on a
    // merged-/usr host `/bin /lib /lib64 /sbin` are symlinks into `/usr`, but
    // binding `/usr` does NOT recreate them, so a `/usr`-only policy leaves the
    // child with no `/bin/sh` and no dynamic loader (`/lib64/ld-linux-*.so`) — every
    // dynamically-linked exec fails with "No such file or directory". We re-add the
    // host's own top-level symlinks with `--symlink`, layered over the already-bound
    // paths (bwrap applies argv in order; the target must be bound first). This binds
    // nothing — a recreated link only resolves to what an existing bind already
    // exposed, at that bind's mode — so it cannot widen access. Emitted before the
    // terminator. Fully additive and fail-tolerant: any probe error is skipped and
    // never blocks the spawn or alters a policy bind (ADR-0011 §5, fail-closed).
    let fs_map: BTreeMap<PathBuf, FsMode> = policy.fs.iter().cloned().collect();
    for (target, link) in usrmerge_links(&fs_map) {
        argv.push("--symlink".to_string());
        argv.push(target.to_string_lossy().into_owned());
        argv.push(link.to_string_lossy().into_owned());
    }

    // End bwrap's options: everything after `--` is the program to run, which the
    // chokepoint appends (`program ++ args`).
    argv.push("--".to_string());
    argv
}

/// Probe the host's top-level (`/`, depth 1) directory and collect the
/// `(target, link)` pairs to recreate as `bwrap --symlink TARGET LINK`, so a policy
/// that binds a read-only system root (e.g. `/usr`) is usable on a merged-/usr host.
///
/// This is the **thin, failure-tolerant host shell** around the pure
/// [`usrmerge_symlink`] predicate (which holds all the policy logic and does no
/// I/O). It reads `/` once, and for each entry that is a symlink, reads its target
/// and asks the predicate whether to emit it against `fs`. Every filesystem call is
/// **fail-tolerant**: an unreadable entry, a `symlink_metadata`/`read_link` error,
/// or an unreadable `/` is **skipped** — never propagated. This is purely additive
/// convenience (ADR-0011 §5, fail-closed): failing to add a convenience link must
/// never fail the spawn nor drop/alter a policy bind. It also **never widens** a
/// grant: `--symlink` creates no mount, only a name resolving into an
/// already-bound tree at that bind's existing mode.
fn usrmerge_links(fs: &BTreeMap<PathBuf, FsMode>) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let Ok(read_dir) = std::fs::read_dir("/") else {
        // Cannot probe `/` ⇒ emit nothing (fail-tolerant; binds are unaffected).
        return out;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let host_path = Path::new("/").join(&name);
        // Only top-level symlinks are candidates; `symlink_metadata` does NOT follow.
        let is_symlink =
            std::fs::symlink_metadata(&host_path).is_ok_and(|m| m.file_type().is_symlink());
        if !is_symlink {
            continue;
        }
        // Read the link target VERBATIM (preserving relative form, e.g. `usr/bin`).
        let Ok(target) = std::fs::read_link(&host_path) else {
            continue;
        };
        if let Some(emission) = usrmerge_symlink(&name, &target, fs) {
            out.push(emission);
        }
    }
    out
}

/// The **pure**, I/O-free predicate: given a host top-level entry `name`, its
/// readlink `target` (verbatim, possibly relative), and the composed policy `fs`,
/// decide whether to recreate `/<name>` as a `bwrap --symlink`. Returns
/// `Some((target_verbatim, /<name>))` to emit, or `None` to skip.
///
/// `bwrap --symlink TARGET LINK` creates a *symlink only* — it mounts nothing — so a
/// recreated link can resolve **only** into a tree some explicit bind already
/// exposed, at that bind's mode. It therefore cannot widen access; the conditions
/// below are about not creating a *dangling* or *misleading* link, and staying
/// conservative when the destination region is writable or volatile.
///
/// Recreate `/<name>` iff **all** hold:
/// 1. (the caller already established `/<name>` IS a host symlink);
/// 2. `/<name>` is **not** already a key in `fs`, **and** no `fs` key is a strict
///    descendant of `/<name>` — never shadow an explicit bind, nor orphan a bind
///    mounted *under* the name we would recreate;
/// 3. the target, resolved to an absolute path (relative targets are joined onto
///    `/`) and then **lexically normalized** — `.` components dropped, `..`
///    components folded by popping the preceding segment, a `..` that would escape
///    above root rejected (⇒ skip) — is within (`==` or under) some `(P, ReadOnly)`
///    entry of `fs`. We do **not** canonicalize against the disk or follow further;
///    the normalization is purely lexical so the predicate's containment/volatile
///    reasoning matches the kernel's, and so `..`/`.` cannot fool `starts_with`; **and**
/// 4. that destination is **safe**: its **most-specific** covering grant is itself
///    `ReadOnly` (so the region is not a writable store, and not a read-only
///    carve-out island nested under a read-write parent), and the resolved target is
///    not under a volatile/private mount (`/proc`, `/dev`, `/sys`, `/run`, `/tmp`).
///
/// On a merged host this yields `/bin->usr/bin`, `/lib->usr/lib`, `/lib64->usr/lib64`,
/// `/sbin->usr/sbin` for a `read_only "/usr"` policy and **nothing** on a non-merged
/// host (where `/bin` is a real directory, failing condition 1 at the shell). No
/// tool/distro name is hardcoded — it is driven entirely by the host's own links.
fn usrmerge_symlink(
    name: &OsStr,
    target: &Path,
    fs: &BTreeMap<PathBuf, FsMode>,
) -> Option<(PathBuf, PathBuf)> {
    let link = Path::new("/").join(name);

    // (2) Never shadow an explicit policy bind for the same name, NOR a bind mounted
    // *under* the name we would recreate: a `--symlink usr/bin /bin` over a host
    // `/bin -> usr/bin` would orphan a real `/bin/foo` mountpoint (additivity
    // violation). Skip on an exact key OR any strict descendant key.
    if fs.keys().any(|k| k == &link || k.starts_with(&link)) {
        return None;
    }

    // Resolve the verbatim target to an absolute path WITHOUT following further:
    // relative ⇒ join onto `/`; absolute ⇒ as-is. Then LEXICALLY normalize (fold
    // `.`/`..`) so the predicate's containment/volatile reasoning matches the
    // kernel's. (We keep the verbatim form for the emitted `--symlink` argument; this
    // resolved+normalized form is only for the predicate.) A `..` escaping above root
    // is never something we recreate.
    let absolute = if target.is_absolute() {
        target.to_path_buf()
    } else {
        Path::new("/").join(target)
    };
    let resolved = normalize_lexical(&absolute)?;

    // (4) Never recreate links into volatile/private mounts: these are bwrap's own
    // synthesized or transient trees, not stable RO host roots.
    const VOLATILE: [&str; 5] = ["/proc", "/dev", "/sys", "/run", "/tmp"];
    if VOLATILE.iter().any(|v| resolved.starts_with(v)) {
        return None;
    }

    // (3)+(4): find the MOST-SPECIFIC grant covering the resolved target. The safe
    // destination is one whose nearest enclosing grant is ReadOnly — that excludes
    // both a target under a ReadWrite root and a ReadOnly carve-out nested under a
    // ReadWrite parent (whose nearest grant for a deeper path could be the carve-out,
    // but the carve-out's own region is a writable store). We pick the longest `P`
    // (by component count) that is an ancestor-or-equal of `resolved`.
    let covering = fs
        .iter()
        .filter(|(p, _)| resolved.starts_with(p))
        .max_by_key(|(p, _)| p.components().count());

    match covering {
        // The nearest covering grant is ReadOnly AND that grant has no ReadWrite
        // ancestor in `fs` (a RO root, not a sealed island inside a RW store) ⇒ safe.
        Some((p, FsMode::ReadOnly)) if !has_read_write_ancestor(p, fs) => {
            Some((target.to_path_buf(), link))
        }
        // Covered by nothing, by a ReadWrite grant, or by a RO carve-out under a RW
        // parent ⇒ conservatively skip.
        _ => None,
    }
}

/// Lexically normalize an **absolute** path, folding `.` and `..` components
/// **without** touching the filesystem (no symlink following, no canonicalization).
/// `CurDir` (`.`) is dropped; `ParentDir` (`..`) pops the preceding `Normal`
/// segment. The leading `RootDir` is the anchor. Returns `None` if a `..` would pop
/// **above** root — a target escaping the filesystem root is never something
/// [`usrmerge_symlink`] recreates. Used so the predicate's containment and volatile
/// checks reason about the path the kernel would actually resolve, defeating a
/// `..`/`.` that would otherwise fool lexical `starts_with`.
fn normalize_lexical(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut out: Vec<&OsStr> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {} // the anchor; `out` empty ⇒ rooted at `/`
            Component::CurDir => {}  // `.` ⇒ no-op
            // Pop the last `Normal` segment; popping above root ⇒ reject (`?`).
            Component::ParentDir => {
                out.pop()?;
            }
            Component::Normal(seg) => out.push(seg),
            // Prefixes don't occur on the unix absolute paths we handle; be safe.
            Component::Prefix(_) => return None,
        }
    }
    let mut buf = PathBuf::from("/");
    for seg in out {
        buf.push(seg);
    }
    Some(buf)
}

/// Whether some **strict** ancestor of `path` in `fs` is granted [`FsMode::ReadWrite`]
/// — i.e. `path` is a read-only carve-out nested inside a read-write region rather
/// than a standalone read-only root. Used by [`usrmerge_symlink`] condition (4) to
/// refuse recreating a top-level link into such a writable-store island.
fn has_read_write_ancestor(path: &Path, fs: &BTreeMap<PathBuf, FsMode>) -> bool {
    fs.iter()
        .any(|(p, mode)| *mode == FsMode::ReadWrite && p.as_path() != path && path.starts_with(p))
}

/// Whether a composed [`NetworkMode`] unshares the network namespace
/// (`None`/`Loopback` do; `Host` does not).
fn unshares_net(mode: NetworkMode) -> bool {
    matches!(mode, NetworkMode::None | NetworkMode::Loopback)
}

/// The **pure**, I/O-free bind flag for one composed `fs` entry:
///
/// | mode | path | flag |
/// |---|---|---|
/// | [`FsMode::ReadOnly`] | any | `--ro-bind` |
/// | [`FsMode::ReadWrite`] | at or under `/dev` | `--dev-bind` |
/// | [`FsMode::ReadWrite`] | anything else | `--bind` |
///
/// **Why the device case exists.** The policy binds are emitted *after* the
/// mandatory `--dev /dev`, so a granted node lands inside bwrap's synthesized
/// `/dev` tmpfs — and bwrap remounts a plain `--bind` with `MS_NODEV`, on which the
/// kernel refuses to open *any* device node. The grant is honored (the path is
/// there, it is writable) but arrives as an unopenable file, which is why a config
/// that hands a run the GPU node still rendered in software. `--dev-bind` is
/// bwrap's own "bind, allowing device access", and the only bind that does not set
/// that flag.
///
/// **Why only read-write.** bwrap has no read-only device bind; the pairing would
/// be `--dev-bind` plus `--remount-ro`, and a read-only *mount* stops neither writes
/// nor ioctls to a device node anyway — it would promise what it does not deliver.
/// Device access is therefore what a `read_write` grant buys, and only that.
///
/// **Containment, not string prefix**: [`Path::starts_with`] compares components, so
/// `/development` and `/dev-tools` do **not** match, while `/dev` itself does (it is
/// reflexive). A `read_write "/dev"` wholesale is legal and dev-binds the *host*
/// `/dev` over bwrap's own tmpfs — the policy binds come after `--dev`, so the later
/// bind wins. That is an author asking for the host `/dev`, not an oversight. There
/// are no carve-outs inside `/dev` either: a read-write `/dev/shm` or `/dev/pts`
/// dev-binds too (a tmpfs of plain files, and a devpts mount that is *better* usable
/// this way), and a special-case list would be one more thing to keep current.
///
/// Nothing is widened that the policy did not name: deny-by-default is untouched and
/// the rule fires only on an explicit read-write grant, per path, by name.
///
/// **Two shapes set aside.** A `gpu none|host` **DSL key** would be platform-neutral
/// but is a third axis in the algebra — `ALLOWED_KEYS`/`settings_keys()`, a mode enum
/// with its own parse and meet, a `ResolvedPolicy` field, a `WideningAxis` variant
/// with message and fix prose, both manuals' key tables, and the drift-guarded VS
/// Code grammar — and it would *still* hard-code the device paths here, so `gpu host`
/// would mean whatever that list happened to be: a config key whose meaning the
/// config cannot state. A **stat-based rule** ("this path looks like a device node,
/// so widen it") makes the widening depend on host state at spawn rather than on
/// what the author wrote, and puts a host probe in an otherwise pure mapping. This
/// rule is purely syntactic on the composed path, so a policy naming a node that does
/// not exist on this host fails exactly as it fails today.
fn bind_flag(path: &Path, mode: FsMode) -> &'static str {
    match mode {
        FsMode::ReadOnly => "--ro-bind",
        FsMode::ReadWrite if path.starts_with("/dev") => "--dev-bind",
        FsMode::ReadWrite => "--bind",
    }
}

#[cfg(test)]
mod tests {
    //! Pure [`ResolvedPolicy`] → `bwrap` argv tests: each builds a composed policy
    //! directly and asserts the assembled launcher without executing `bwrap`
    //! (construction is string assembly; the live exec test is in `afkd-app`).
    //! No `SettingsTree`/`SpawnDirs` appear here — this crate consumes only the
    //! already-composed, already-validated policy.

    use super::*;
    use std::path::{Path, PathBuf};

    /// Build a [`ResolvedPolicy`] from a network mode and `(path, mode)` fs entries.
    fn resolved(network: NetworkMode, fs: &[(&str, FsMode)]) -> ResolvedPolicy {
        ResolvedPolicy {
            network,
            fs: fs.iter().map(|(p, m)| (PathBuf::from(p), *m)).collect(),
        }
    }

    /// The argv `BwrapConfiner` produces for `policy`.
    fn launcher_for(policy: ResolvedPolicy) -> Vec<String> {
        BwrapConfiner
            .confine(&policy)
            .expect("v1 confine is infallible")
            .launcher
    }

    #[test]
    fn network_none_unshares_net() {
        let argv = launcher_for(resolved(NetworkMode::None, &[]));
        assert_eq!(argv[0], "bwrap");
        assert!(argv.contains(&"--die-with-parent".to_string()));
        assert!(argv.contains(&"--unshare-net".to_string()));
        assert_eq!(argv.last().unwrap(), "--");
    }

    #[test]
    fn network_loopback_also_unshares_net_in_v1() {
        // v1: loopback is an isolated loopback namespace — same bwrap flag as none
        // (relays deferred, ADR-0008 §12).
        let argv = launcher_for(resolved(NetworkMode::Loopback, &[]));
        assert!(argv.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn network_host_does_not_unshare_net() {
        let argv = launcher_for(resolved(NetworkMode::Host, &[]));
        assert!(
            !argv.contains(&"--unshare-net".to_string()),
            "host keeps full network: no unshare"
        );
    }

    #[test]
    fn read_only_entry_becomes_a_ro_bind() {
        let argv = launcher_for(resolved(NetworkMode::Host, &[("/usr", FsMode::ReadOnly)]));
        let i = argv.iter().position(|a| a == "--ro-bind").expect("ro-bind");
        assert_eq!(&argv[i..i + 3], ["--ro-bind", "/usr", "/usr"]);
    }

    #[test]
    fn read_write_entry_becomes_a_bind() {
        let argv = launcher_for(resolved(NetworkMode::Host, &[("/data", FsMode::ReadWrite)]));
        let i = argv.iter().position(|a| a == "--bind").expect("bind");
        assert_eq!(&argv[i..i + 3], ["--bind", "/data", "/data"]);
    }

    #[test]
    fn read_write_entry_under_dev_becomes_a_dev_bind() {
        // A granted device node must arrive as a *device*: a plain `--bind` inside
        // the synthesized `/dev` is remounted `nodev`, so `open()` on the node fails
        // however writable the bind is.
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[("/dev/dri/renderD128", FsMode::ReadWrite)],
        ));
        let i = argv
            .iter()
            .position(|a| a == "--dev-bind")
            .expect("the device bind flag");
        assert_eq!(
            &argv[i..i + 3],
            ["--dev-bind", "/dev/dri/renderD128", "/dev/dri/renderD128"]
        );
        assert!(
            !argv.iter().any(|a| a == "--bind"),
            "the plain bind must not also be emitted: {argv:?}"
        );
    }

    #[test]
    fn a_wholesale_dev_grant_is_also_a_dev_bind() {
        // `starts_with` is reflexive, so `read_write "/dev"` matches itself: the host
        // `/dev` dev-binds over bwrap's own tmpfs (the policy binds follow `--dev`,
        // and the later bind wins). An author asking for the host /dev gets it.
        let argv = launcher_for(resolved(NetworkMode::None, &[("/dev", FsMode::ReadWrite)]));
        let i = argv
            .iter()
            .position(|a| a == "--dev-bind")
            .expect("the device bind flag");
        assert_eq!(&argv[i..i + 3], ["--dev-bind", "/dev", "/dev"]);
        // The mandatory `--dev /dev` still leads: the policy bind layers over it.
        let synthesized = argv
            .windows(2)
            .position(|w| w == ["--dev", "/dev"])
            .expect("the synthesized /dev");
        assert!(
            synthesized < i,
            "the policy dev-bind must follow bwrap's own --dev: {argv:?}"
        );
    }

    #[test]
    fn read_only_under_dev_stays_a_ro_bind() {
        // bwrap has no read-only device bind, and a read-only *mount* stops neither
        // writes nor ioctls to a node — so device access is what a read_write grant
        // buys, and only that.
        let argv = launcher_for(resolved(
            NetworkMode::Host,
            &[("/dev/dri", FsMode::ReadOnly)],
        ));
        let i = argv.iter().position(|a| a == "--ro-bind").expect("ro-bind");
        assert_eq!(&argv[i..i + 3], ["--ro-bind", "/dev/dri", "/dev/dri"]);
        assert!(
            !argv.iter().any(|a| a == "--dev-bind"),
            "a read-only grant gains no device access: {argv:?}"
        );
    }

    #[test]
    fn a_dev_prefixed_sibling_is_not_a_device_bind() {
        // Containment is component-wise, not a string prefix: `/development` and
        // `/dev-tools` share the four bytes and nothing else, and a trailing slash
        // is a non-issue (`/dev/dri/` has the same components as `/dev/dri`).
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[
                ("/dev-tools", FsMode::ReadWrite),
                ("/development", FsMode::ReadWrite),
            ],
        ));
        assert!(
            argv.windows(3)
                .any(|w| w == ["--bind", "/dev-tools", "/dev-tools"]),
            "/dev-tools stays a plain bind: {argv:?}"
        );
        assert!(
            argv.windows(3)
                .any(|w| w == ["--bind", "/development", "/development"]),
            "/development stays a plain bind: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "--dev-bind"),
            "a near miss must not buy device access: {argv:?}"
        );
    }

    #[test]
    fn every_policy_unshares_the_pid_namespace() {
        // `--unshare-pid` is *mechanism*, not policy: it is emitted for every network
        // mode and every fs grant, with no key to turn it off. It is what makes the
        // whole confined tree die with the step (`--die-with-parent` is a single
        // PDEATHSIG that a fork does not inherit) and what makes the `--proc` mount a
        // private procfs rather than the host's — so a future reader tempted to make
        // it an axis would be weakening two guarantees at once.
        let cases = [
            // `Host` emits no `--unshare-net` at all: the pid unshare is independent
            // of the network axis, not a side effect of it.
            (
                "network host",
                resolved(NetworkMode::Host, &[("/usr", FsMode::ReadOnly)]),
            ),
            (
                "network none",
                resolved(NetworkMode::None, &[("/usr", FsMode::ReadOnly)]),
            ),
            (
                "network loopback",
                resolved(NetworkMode::Loopback, &[("/usr", FsMode::ReadOnly)]),
            ),
            // An empty grant binds nothing: independent of the fs axis too.
            ("empty fs grant", resolved(NetworkMode::None, &[])),
        ];
        for (what, policy) in cases {
            let argv = launcher_for(policy);
            assert_eq!(argv[1], "--die-with-parent", "{what}: argv = {argv:?}");
            assert_eq!(
                argv[2], "--unshare-pid",
                "{what}: the pid namespace is unshared directly after the lifetime \
                 flag, before the mounts: argv = {argv:?}"
            );
            assert_eq!(
                &argv[3..5],
                ["--proc", "/proc"],
                "{what}: the private /proc follows the pid unshare that makes it \
                 private: argv = {argv:?}"
            );
        }
    }

    #[test]
    fn a_dev_grant_does_not_disturb_the_other_binds() {
        // The "byte for byte, including order" assertion: a mixed policy in the
        // canonical sorted order. Only the flag token of the /dev entry may differ
        // from what today's mapping emits — every other triple, and the prefix, is
        // unchanged.
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[
                ("/data", FsMode::ReadWrite),
                ("/dev/dri", FsMode::ReadWrite),
                ("/usr", FsMode::ReadOnly),
            ],
        ));
        assert_eq!(argv[0], "bwrap");
        assert_eq!(argv[1], "--die-with-parent");
        assert_eq!(argv[2], "--unshare-pid");
        assert_eq!(&argv[3..5], ["--proc", "/proc"]);
        assert_eq!(&argv[5..7], ["--dev", "/dev"]);
        assert_eq!(argv[7], "--unshare-net");
        assert_eq!(&argv[8..11], ["--bind", "/data", "/data"]);
        assert_eq!(&argv[11..14], ["--dev-bind", "/dev/dri", "/dev/dri"]);
        assert_eq!(&argv[14..17], ["--ro-bind", "/usr", "/usr"]);
        assert_eq!(argv.last().unwrap(), "--");
    }

    #[test]
    fn structural_dir_in_fs_is_bound_rw() {
        // compose folds the working dir into `fs` as read-write (§4.3); the backend
        // just emits whatever `fs` says — it derives no structural dirs itself.
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[("/work/tree", FsMode::ReadWrite)],
        ));
        assert!(
            argv.windows(3)
                .any(|w| w == ["--bind", "/work/tree", "/work/tree"]),
            "structural working_dir bound RW: argv = {argv:?}"
        );
    }

    #[test]
    fn full_policy_assembles_in_documented_order() {
        // die-with-parent + pid unshare + private proc/dev + network + ro + rw,
        // terminated by `--`, deny-by-default. The composed fs is sorted by path.
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[("/data", FsMode::ReadWrite), ("/usr", FsMode::ReadOnly)],
        ));
        assert_eq!(argv[0], "bwrap");
        assert_eq!(argv[1], "--die-with-parent");
        // The pid namespace is unshared before the mounts, and is what makes the
        // `/proc` below private (bubblewrap bind-mounts the host's procfs while the
        // pid namespace is shared) as well as what tears the whole tree down.
        assert_eq!(argv[2], "--unshare-pid");
        // Minimal /proc and /dev are always mounted (ADR-0011 §4.2): bwrap
        // synthesizes /dev and the pid namespace makes /proc private, so they precede
        // the fs binds and do not weaken deny-by-default.
        assert_eq!(&argv[3..5], ["--proc", "/proc"]);
        assert_eq!(&argv[5..7], ["--dev", "/dev"]);
        assert_eq!(argv[7], "--unshare-net");
        // fs entries are emitted in `policy.fs` order (here as given to `resolved`).
        assert_eq!(&argv[8..11], ["--bind", "/data", "/data"]);
        assert_eq!(&argv[11..14], ["--ro-bind", "/usr", "/usr"]);
        // After the binds the (host-dependent) usrmerge `--symlink` block may appear,
        // then the terminator `--` is always LAST. We assert the documented order of
        // everything up to and including the binds plus the terminator position
        // host-independently (the symlink block itself is proven by its own tests).
        assert_eq!(argv.last().unwrap(), "--");
        let bind_end = 14; // first index after the two binds
        let terminator = argv.iter().position(|a| a == "--").expect("terminator");
        assert!(
            terminator >= bind_end,
            "the terminator follows the binds (and any usrmerge symlinks): {argv:?}"
        );
        // Anything between the binds and `--` must be only complete `--symlink` triples.
        let between = &argv[bind_end..terminator];
        assert!(
            between.len().is_multiple_of(3) && between.chunks(3).all(|c| c[0] == "--symlink"),
            "only usrmerge --symlink triples may sit between the binds and `--`: {between:?}"
        );
    }

    #[test]
    fn read_only_carveout_binds_after_its_read_write_parent() {
        // ADR-0015 §6 security property at the mechanism layer: the backing store
        // `.git` is bound read-write, and `.git/hooks` (a read-only carve-out) is
        // bound read-only AFTER it. bwrap applies binds in order with later-wins, so
        // emitting `--bind .git` then `--ro-bind .git/hooks` makes hooks read-only
        // inside the read-write `.git`. The composed `fs` is canonically sorted
        // ancestor-before-descendant, which is exactly this order.
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[
                ("/repo/.git", FsMode::ReadWrite),
                ("/repo/.git/config", FsMode::ReadOnly),
                ("/repo/.git/hooks", FsMode::ReadOnly),
            ],
        ));
        let parent = argv
            .windows(3)
            .position(|w| w == ["--bind", "/repo/.git", "/repo/.git"])
            .expect("read-write .git bound");
        let hooks = argv
            .windows(3)
            .position(|w| w == ["--ro-bind", "/repo/.git/hooks", "/repo/.git/hooks"])
            .expect("read-only hooks bound");
        let config = argv
            .windows(3)
            .position(|w| w == ["--ro-bind", "/repo/.git/config", "/repo/.git/config"])
            .expect("read-only config bound");
        assert!(
            parent < hooks && parent < config,
            "the read-write parent bind must precede the read-only carve-out binds \
             so bwrap's later-bind-wins renders the carve-outs read-only: {argv:?}"
        );
    }

    #[test]
    fn empty_fs_binds_nothing_but_proc_dev() {
        // Both halves of the name over one fixture. Deny-by-default: an empty
        // composed grant binds NO host path. And `/proc`/`/dev` are nonetheless
        // always mounted — a bwrap-synthesized `/dev` and a `/proc` that is private
        // because the pid namespace is unshared (with it shared, bubblewrap would
        // bind-mount the host's procfs), rather than host binds — so they make the
        // sandbox usable (stdio redirection needs `/dev/null`) without weakening
        // deny-by-default.
        let argv = launcher_for(resolved(NetworkMode::None, &[]));
        assert!(argv.contains(&"--unshare-pid".to_string()));
        assert!(argv.windows(2).any(|w| w == ["--proc", "/proc"]));
        assert!(argv.windows(2).any(|w| w == ["--dev", "/dev"]));
        assert!(
            !argv.iter().any(|a| a == "--ro-bind" || a == "--bind"),
            "no host path is bound under an empty grant: {argv:?}"
        );
    }

    #[test]
    fn confine_adds_no_env_to_the_launch_plan() {
        // The other half of the returned `LaunchPlan` — the chokepoint folds `env`
        // into the child's environment, and this backend's whole mechanism is the
        // argv prefix (its doc: "the plan carries no env additions"). Nothing else
        // asserts it, so a backend that started smuggling `LD_PRELOAD`-shaped
        // variables into every confined spawn would go unnoticed.
        let plan = BwrapConfiner
            .confine(&resolved(
                NetworkMode::None,
                &[("/usr", FsMode::ReadOnly), ("/work", FsMode::ReadWrite)],
            ))
            .expect("v1 confine is infallible");
        assert!(
            plan.env.is_empty(),
            "the bwrap plan contributes no environment: {:?}",
            plan.env
        );
    }

    #[test]
    fn paths_with_spaces_and_unicode_stay_single_argv_elements() {
        // `to_launcher` formats data into an argv, and a bind path is user data: a
        // project dir with a space, an em-dash or a non-ASCII name is ordinary. Each
        // path must arrive as exactly ONE element — twice, source and dest, adjacent
        // to its flag — because the chokepoint execs this vector directly with no
        // shell to re-split it. A `format!("{flag} {p} {p}")` slip would still read
        // fine in a debug dump and would break only on these paths.
        let awkward = "/home/åsa/My Projects/afkd — v2/data";
        let argv = launcher_for(resolved(
            NetworkMode::None,
            &[(awkward, FsMode::ReadWrite), ("/usr", FsMode::ReadOnly)],
        ));
        let i = argv
            .iter()
            .position(|a| a == "--bind")
            .expect("the rw bind flag");
        assert_eq!(&argv[i..i + 3], ["--bind", awkward, awkward]);
        assert_eq!(
            argv.iter().filter(|a| a.as_str() == awkward).count(),
            2,
            "the path appears exactly twice, unsplit: {argv:?}"
        );
    }

    // --- usrmerge symlink reconstruction (the PURE predicate, table-tested) ---
    //
    // On a merged-/usr host `/bin /lib /lib64 /sbin` are symlinks into `/usr`. A
    // policy that binds `/usr` (read-only) but not those top-level links leaves the
    // child without `/bin/sh` or the dynamic loader, so nothing can exec. The
    // backend reconstructs the host's own top-level symlinks over the bound paths
    // with `--symlink`. `usrmerge_symlink` is the SAFE, I/O-free predicate that
    // decides whether (and what) to emit; the host shell feeds it real readlink
    // targets. These tests cover the predicate's branches directly.

    use std::ffi::OsStr;

    /// A `BTreeMap` policy fs from `(path, mode)` pairs, the shape the predicate
    /// consults (the canonical composed grant, keyed by path).
    fn fs_map(entries: &[(&str, FsMode)]) -> std::collections::BTreeMap<PathBuf, FsMode> {
        entries
            .iter()
            .map(|(p, m)| (PathBuf::from(p), *m))
            .collect()
    }

    #[test]
    fn usrmerge_merged_host_bin_into_ro_usr_emits_symlink() {
        // `/bin -> usr/bin` (relative, the real Arch/Fedora form) with `/usr`
        // read-only ⇒ recreate `/bin` as a symlink to the VERBATIM target so it
        // resolves into the already-bound `/usr`. No widening: `--symlink` binds
        // nothing.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly), ("/etc/ssl", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/bin"), &fs);
        assert_eq!(
            got,
            Some((PathBuf::from("usr/bin"), PathBuf::from("/bin"))),
            "merged /bin into RO /usr must emit `--symlink usr/bin /bin`"
        );
    }

    #[test]
    fn usrmerge_absolute_target_resolves_and_emits() {
        // An absolute readlink target (e.g. `/usr/bin`) is handled too: it resolves
        // to itself, lands under RO `/usr`, and the LINK target is the verbatim
        // (here absolute) string.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("/usr/bin"), &fs);
        assert_eq!(
            got,
            Some((PathBuf::from("/usr/bin"), PathBuf::from("/bin")))
        );
    }

    #[test]
    fn usrmerge_lib64_into_ro_usr_emits() {
        // `/lib64 -> usr/lib` — the loader path — must be recreated so dynamic
        // binaries can exec.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("lib64"), Path::new("usr/lib"), &fs);
        assert_eq!(
            got,
            Some((PathBuf::from("usr/lib"), PathBuf::from("/lib64")))
        );
    }

    #[test]
    fn usrmerge_target_under_read_write_emits_nothing() {
        // If the resolved target lands under a READ-WRITE grant, do NOT emit: a
        // recreated link there could expose writable host state through a
        // convenience link. Conservative: skip.
        let fs = fs_map(&[("/usr", FsMode::ReadWrite)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/bin"), &fs);
        assert_eq!(got, None, "target under a RW grant must not be recreated");
    }

    #[test]
    fn usrmerge_target_under_volatile_mount_emits_nothing() {
        // Even if some bind covers them, targets under /proc /dev /sys /run /tmp are
        // never recreated — these are private/volatile bwrap mounts, not stable RO
        // host trees; a link into them is meaningless or risky.
        for vol in ["/proc/x", "/dev/x", "/sys/x", "/run/x", "/tmp/x"] {
            // Bind a RO ancestor so condition (3) would otherwise hold.
            let root = format!(
                "/{}",
                vol.trim_start_matches('/').split('/').next().unwrap()
            );
            let fs = fs_map(&[(root.as_str(), FsMode::ReadOnly)]);
            let got = usrmerge_symlink(OsStr::new("link"), Path::new(vol), &fs);
            assert_eq!(got, None, "target under {vol} must not be recreated");
        }
    }

    #[test]
    fn usrmerge_name_already_an_explicit_bind_emits_nothing() {
        // If `/bin` is itself an explicit policy.fs key, the policy already decided
        // how to expose it — never shadow it with a synthesized symlink.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly), ("/bin", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/bin"), &fs);
        assert_eq!(got, None, "an explicit /bin bind must not be shadowed");
    }

    #[test]
    fn usrmerge_target_not_under_any_ro_bind_emits_nothing() {
        // A dangling link whose target is bound by nothing (here `/usr` is bound but
        // the target points at `/opt/...`) must not be recreated — it would dangle.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("foo"), Path::new("opt/bar"), &fs);
        assert_eq!(
            got, None,
            "target outside every RO bind must not be recreated"
        );
    }

    #[test]
    fn usrmerge_target_under_ro_carveout_nested_in_rw_emits_nothing() {
        // Condition (4): the most-specific covering grant decides. If the resolved
        // target's nearest enclosing grant is a RO carve-out that is itself nested
        // inside a RW parent, the region is a writable store with a sealed island —
        // do NOT recreate a top-level link into it (conservative).
        let fs = fs_map(&[
            ("/store", FsMode::ReadWrite),
            ("/store/sealed", FsMode::ReadOnly),
        ]);
        let got = usrmerge_symlink(OsStr::new("s"), Path::new("store/sealed/x"), &fs);
        assert_eq!(
            got, None,
            "a RO carve-out nested under a RW parent is not a stable RO root"
        );
    }

    #[test]
    fn usrmerge_target_under_plain_ro_root_emits() {
        // The safe case: the most-specific covering grant is RO and has no RW
        // ancestor — a genuine stable read-only system tree. Emit.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly), ("/usr/local", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/bin"), &fs);
        assert_eq!(got, Some((PathBuf::from("usr/bin"), PathBuf::from("/bin"))));
    }

    #[test]
    fn usrmerge_equal_to_ro_bind_root_emits() {
        // Condition (3) uses starts_with, so a target EQUAL to a RO bind root (a
        // link `/u -> usr` with `/usr` bound, target `/usr`) is "within" it.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("u"), Path::new("usr"), &fs);
        assert_eq!(got, Some((PathBuf::from("usr"), PathBuf::from("/u"))));
    }

    // --- DEFECT 1: `..`/`.` in the target must be folded before reasoning ------

    #[test]
    fn usrmerge_dotdot_escaping_ro_into_sensitive_path_emits_nothing() {
        // `usr/../etc/shadow` resolves (kernel) to `/etc/shadow`, NOT under `/usr`.
        // Lexical `starts_with` is fooled into thinking it's under RO `/usr`; the
        // normalizer must fold the `..` and reject (nothing covers `/etc/shadow`).
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/../etc/shadow"), &fs);
        assert_eq!(
            got, None,
            "a `..` escaping the RO root must be folded, not trusted lexically"
        );
    }

    #[test]
    fn usrmerge_dotdot_escaping_into_volatile_emits_nothing() {
        // `usr/../tmp/x` folds to `/tmp/x` — under the volatile guard. Lexically
        // `/usr/../tmp/x` does NOT start_with `/tmp`, so without normalization the
        // volatile guard is bypassed.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/../tmp/x"), &fs);
        assert_eq!(
            got, None,
            "a `..` into a volatile mount must be caught after folding"
        );
    }

    #[test]
    fn usrmerge_dotdot_escaping_into_read_write_emits_nothing() {
        // `usr/../etc/x` folds to `/etc/x` — under RW `/etc`. Without normalization
        // the predicate believes the most-specific covering grant is RO `/usr`.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly), ("/etc", FsMode::ReadWrite)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/../etc/x"), &fs);
        assert_eq!(
            got, None,
            "a `..` into a RW region must be seen as RW after folding"
        );
    }

    #[test]
    fn usrmerge_curdir_components_are_folded_and_still_emit() {
        // `./usr/./bin` folds to `/usr/bin` (CurDir ignored) and still emits the
        // VERBATIM target — covers the `CurDir` branch of the normalizer.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("./usr/./bin"), &fs);
        assert_eq!(
            got,
            Some((PathBuf::from("./usr/./bin"), PathBuf::from("/bin"))),
            "`.` components fold away; target still emits verbatim"
        );
    }

    #[test]
    fn usrmerge_target_escaping_root_emits_nothing() {
        // A target whose `..` would pop ABOVE root (`../etc`) escapes the filesystem
        // root and is never something we recreate — the normalizer returns None.
        let fs = fs_map(&[("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("../etc"), &fs);
        assert_eq!(got, None, "a target escaping root must be rejected");
    }

    // --- DEFECT 2: a bind UNDER the symlink name must also block emission ------

    #[test]
    fn usrmerge_bind_nested_under_link_name_emits_nothing() {
        // A policy that binds a path UNDER the host symlink (`read_write "/bin/foo"`
        // on a merged host where `/bin -> usr/bin`) yields key `/bin/foo` but NOT
        // `/bin`. Emitting `--symlink usr/bin /bin` would orphan the real `/bin/foo`
        // mountpoint — an additivity violation. Skip.
        let fs = fs_map(&[("/bin/foo", FsMode::ReadWrite), ("/usr", FsMode::ReadOnly)]);
        let got = usrmerge_symlink(OsStr::new("bin"), Path::new("usr/bin"), &fs);
        assert_eq!(
            got, None,
            "a bind nested under /bin must not be shadowed by a recreated link"
        );
    }

    // --- the thin host shell wires the predicate through to argv ---------------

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
            network: NetworkMode::None,
            fs: fs.iter().map(|(p, m)| (p.clone(), *m)).collect(),
        };
        let argv = launcher_for(policy);

        let usr_bind = argv
            .windows(3)
            .position(|w| w == ["--ro-bind", "/usr", "/usr"])
            .expect("/usr is bound read-only");
        let terminator = argv.iter().position(|a| a == "--").expect("terminator");

        // Mirror the shell: for each host top-level symlink, run the pure predicate.
        let mut expected_any = false;
        if let Ok(rd) = std::fs::read_dir("/") {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let path = Path::new("/").join(&name);
                let is_link = std::fs::symlink_metadata(&path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if !is_link {
                    continue;
                }
                let Ok(target) = std::fs::read_link(&path) else {
                    continue;
                };
                if let Some((tgt, link)) = usrmerge_symlink(&name, &target, &fs) {
                    expected_any = true;
                    let trip = [
                        "--symlink".to_string(),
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

    #[test]
    fn no_symlink_emitted_when_usr_is_not_bound() {
        // If no RO grant covers the merge targets (e.g. a bare RW /data policy), the
        // predicate rejects every host link ⇒ no `--symlink` at all.
        let argv = launcher_for(resolved(NetworkMode::None, &[("/data", FsMode::ReadWrite)]));
        assert!(
            !argv.iter().any(|a| a == "--symlink"),
            "no RO bind covering /usr ⇒ no usrmerge links: {argv:?}"
        );
    }
}
