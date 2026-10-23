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
        if matches!(policy.network, NetworkMode::None | NetworkMode::Loopback) {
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
        Ok(LaunchPlan {
            launcher: argv,
            env: Vec::new(),
        })
    }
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
        // The nearest covering grant is ReadOnly AND no strict ancestor of it in `fs`
        // is ReadWrite (a RO root, not a sealed island inside a RW store) ⇒ safe.
        Some((p, FsMode::ReadOnly))
            if !fs
                .iter()
                .any(|(q, mode)| *mode == FsMode::ReadWrite && q != p && p.starts_with(q)) =>
        {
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
/// but is a third axis in the algebra — an `ALLOWED_KEYS` entry, a mode enum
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
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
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
        type Case<'a> = (
            &'a str,
            NetworkMode,
            &'a [(&'a str, FsMode)],
            bool,
            &'a [&'a str],
        );
        // The mechanism prefix every policy gets, in documented order: the lifetime
        // flag, then the pid unshare that both tears the whole tree down and makes
        // the `/proc` mount private, then bwrap's own minimal /proc and /dev.
        const PREFIX: [&str; 7] = [
            "bwrap",
            "--die-with-parent",
            "--unshare-pid",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
        ];
        let awkward = "/home/åsa/My Projects/afkd — v2/data";
        // (label, network, fs, whether the net is unshared, each entry's bind flag).
        // The expected argv is PREFIX, the net flag, `flag P P` per entry in fs
        // order, then `--`. A path is user data and the chokepoint execs this vector
        // with no shell, so each path must stay ONE element.
        let cases: &[Case] = &[
            (
                "the full documented order",
                NetworkMode::None,
                &[("/data", Rw), ("/dev/dri", Rw), ("/usr", Ro)],
                true,
                &["--bind", "--dev-bind", "--ro-bind"],
            ),
            // v1: loopback is an isolated namespace, the same flag as none (relays
            // deferred, ADR-0008 §12).
            ("loopback", NetworkMode::Loopback, &[], true, &[]),
            (
                "host keeps the network",
                NetworkMode::Host,
                &[("/usr", Ro)],
                false,
                &["--ro-bind"],
            ),
            (
                "an empty grant binds no host path",
                NetworkMode::None,
                &[],
                true,
                &[],
            ),
            // `starts_with` is reflexive: the host /dev dev-binds over bwrap's own,
            // after it, so the later bind wins.
            (
                "a wholesale /dev grant",
                NetworkMode::None,
                &[("/dev", Rw)],
                true,
                &["--dev-bind"],
            ),
            // bwrap has no read-only device bind, and a read-only mount stops neither
            // writes nor ioctls: device access is what read_write buys, and only that.
            (
                "read-only under /dev",
                NetworkMode::Host,
                &[("/dev/dri", Ro)],
                false,
                &["--ro-bind"],
            ),
            // Containment is component-wise, not a string prefix.
            (
                "a /dev-prefixed sibling",
                NetworkMode::None,
                &[("/dev-tools", Rw), ("/development", Rw)],
                true,
                &["--bind", "--bind"],
            ),
            (
                "spaces and unicode in a path",
                NetworkMode::None,
                &[(awkward, Rw), ("/usr", Ro)],
                true,
                &["--bind", "--ro-bind"],
            ),
            // ADR-0015 §6: bwrap's later-bind-wins renders the carve-outs read-only
            // inside the read-write store only if the parent is bound first.
            (
                "carve-outs after their read-write parent",
                NetworkMode::None,
                &[
                    ("/repo/.git", Rw),
                    ("/repo/.git/config", Ro),
                    ("/repo/.git/hooks", Ro),
                ],
                true,
                &["--bind", "--ro-bind", "--ro-bind"],
            ),
        ];
        for &(label, network, fs, unshares_net, flags) in cases {
            let plan = BwrapConfiner
                .confine(&resolved(network, fs))
                .expect("v1 confine is infallible");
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
            if unshares_net {
                expected.push("--unshare-net");
            }
            for (flag, (path, _)) in flags.iter().zip(fs) {
                expected.extend([*flag, path, path]);
            }
            expected.push("--");
            assert_eq!(argv, expected, "{label}");
        }
    }

    #[test]
    fn usrmerge_symlink_per_host_link() {
        use FsMode::{ReadOnly as Ro, ReadWrite as Rw};
        let usr = [("/usr", Ro)];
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
        let cases: Vec<Case> = vec![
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
}
