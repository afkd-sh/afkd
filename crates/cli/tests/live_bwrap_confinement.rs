//! Live (gated) bwrap confinement test — ADR-0008 v1.3b.
//!
//! The v1.3a unit tests in `afkd-bwrap` are the **deterministic** proof of the
//! policy → argv mapping (asserted without executing `bwrap`). This test is the
//! complementary **live** validation: it builds a real [`BwrapConfiner`] launch
//! plan, which starts through the afkd binary's network launcher (ADR-0084), so it
//! lives beside that binary in afkd-cli, and **actually exec's** a process under it
//! through the production spawn chokepoint ([`ChildProcessGroups`]), then asserts real
//! OS confinement:
//!
//! - it can **exec** a real command (`/bin/sh -c …`) — the check that surfaces
//!   whether the v1 argv is *usable* (this is what proved `--proc`/`--dev` were
//!   needed: without `/dev/null`, stdio redirection fails);
//! - **filesystem**: it can write inside a declared `read_write` dir, and CANNOT
//!   write a path that was not granted; it can read a declared `read_only` path;
//! - **`network []`**: a connectivity attempt fails (no TCP socket at all);
//! - **the working dir**: it is bound only as the policy grants it, so a step started in a
//!   directory the jail does not grant still starts there but sees it empty and cannot write
//!   in it;
//! - **process teardown**: a job the step backgrounded is gone once the step
//!   returns — the always-on `--unshare-pid` means the whole tree dies with the
//!   sandbox, not just the one process `--die-with-parent` reaches.
//!
//! ## Gating (no silent pass)
//!
//! Confinement depends on facilities the host may lack — `bwrap` may be absent,
//! and unprivileged user namespaces may be **denied**, in particular when the test
//! itself already runs *inside* a sandbox (it may use
//! bwrap/namespaces, and a nested `--unshare-pid`/`--unshare-net` can be refused).
//! When the host
//! cannot sandbox, the test **skips loudly** (an explicit `eprintln!`) rather than
//! failing the suite or pretending it ran. The deterministic unit tests remain the
//! always-on proof.
//!
//! A loud skip is still a *pass*, so on a host that cannot sandbox these tests assert
//! nothing and nobody can tell the difference between "the live proof ran" and "it
//! quietly stopped running". Set **`AFKD_LIVE_SANDBOX=require`** to turn each skip into
//! a failure carrying the same explanation: a host (or CI job) that believes it can
//! sandbox pins that belief with one env var, and the default stays a loud skip.
//!
//! It exercises the **new ADR-0011 path**: a [`SandboxStack`] is composed at the
//! chokepoint (`afkd_sandbox::compose`, which binds the working dir only as the grant
//! reaches it, §4.3) and handed to a real [`BwrapConfiner`].

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use afkd_app::{bwrap_available, bwrap_path};
use afkd_bwrap::BwrapConfiner;
use afkd_engine::context::RunToken;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
use afkd_engine::worktree::Worktrees;
use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
use afkd_system::{ChildProcessGroups, GitWorktrees, SpawnSpec, SpawnStdio};

/// A scalar settings value, the shape a `jail` body parses to.
fn scalar(v: &str) -> SettingsValue {
    SettingsValue::Scalar(v.into())
}

/// A list settings value (multiple paths under one key, e.g. `read_only`).
fn list(vs: &[&str]) -> SettingsValue {
    SettingsValue::List(vs.iter().map(ToString::to_string).collect())
}

/// Builds a single-element [`SandboxStack`] from a `jail` body's `(key, value)`
/// entries — a service's `jail` setting, the attachment the chokepoint composes.
fn stack_of(entries: Vec<(&str, SettingsValue)>) -> SandboxStack {
    let tree = SettingsTree::from_entries(
        entries
            .into_iter()
            .map(|(key, value)| SettingsEntry {
                key: key.to_owned(),
                line: 0,
                value: Some(value),
                block: None,
            })
            .collect(),
    );
    SandboxStack(vec![SandboxPolicy::new(tree)])
}

/// The confiner under test, starting each sandbox through the afkd binary this test built and
/// the `bwrap` the daemon would find.
fn confiner() -> BwrapConfiner {
    BwrapConfiner::new(
        Some(PathBuf::from(env!("CARGO_BIN_EXE_afkd"))),
        bwrap_path(),
    )
}

/// A `read_write` grant of `dir`, the entry a jail needs to write in the working dir.
fn read_write_of(dir: &Path) -> (&'static str, SettingsValue) {
    ("read_write", scalar(&dir.to_string_lossy()))
}

/// Runs `sh -c script` in `working_dir` confined under `stack` (which binds the working dir
/// only as it grants it, §4.3), via the production chokepoint (`compose` →
/// [`BwrapConfiner`]). Returns the child's exit success + stdout.
fn run_confined(stack: &SandboxStack, working_dir: &Path, script: &str) -> (bool, String) {
    let groups = ChildProcessGroups::with_confiner(Box::new(confiner()));
    let spec = SpawnSpec::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .current_dir(working_dir)
        .stdio(SpawnStdio::PipedCapture);
    let output = groups
        .output_tracked("live-bwrap", &spec, stack)
        .expect("the confined child execs");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Whether unprivileged namespaces actually work here: a bare `bwrap` with the namespace a
/// real spawn unshares, past the confiner, so a host that cannot sandbox is told apart from
/// a launcher that cannot raise its walls. If bwrap cannot set the namespace up (nested
/// sandbox, sysctl disabled, a kernel denying `CLONE_NEWPID`), this returns `false` and the
/// live tests skip loudly.
fn user_namespaces_work() -> bool {
    Command::new("bwrap")
        .args([
            "--die-with-parent",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Why the launcher cannot raise a jail's walls on this kernel, as `afkd jail-net
/// --check` says it, or `None` when it can.
fn walls_missing() -> Option<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_afkd"))
        .args(["jail-net", "--check"])
        .output()
        .expect("the afkd binary runs");
    (!out.status.success()).then(|| String::from_utf8_lossy(&out.stderr).trim().to_owned())
}

/// Skips-or-runs gate: bwrap present AND user namespaces actually functional here.
/// Returns `false` (with a loud explanation) when the host cannot sandbox — unless
/// `AFKD_LIVE_SANDBOX=require` is set, in which case the same explanation is a
/// **panic** (see the module header's "Gating" section).
fn can_run_live() -> bool {
    if !bwrap_available() {
        skip_or_fail(
            "SKIP live_bwrap_confinement: `bwrap` not available on this platform \
             (the deterministic afkd-bwrap unit tests remain the proof).",
        );
        return false;
    }
    if !user_namespaces_work() {
        skip_or_fail(
            "SKIP live_bwrap_confinement: bwrap is installed but unprivileged \
             namespaces are not usable here (likely nested inside a sandbox, \
             where userns or `--unshare-pid` is denied). The \
             deterministic afkd-bwrap unit tests remain the proof.",
        );
        return false;
    }
    if let Some(why) = walls_missing() {
        skip_or_fail(&format!(
            "SKIP live_bwrap_confinement: the launcher cannot raise a jail's walls \
             here: {why}. The deterministic afkd-bwrap unit tests remain the proof."
        ));
        return false;
    }
    true
}

/// Announces a skip on `why` — loudly by default, **fatally** under
/// `AFKD_LIVE_SANDBOX=require`. Without the escalation these six tests pass while
/// asserting nothing on a host that cannot sandbox, so nothing distinguishes "the live
/// confinement proof ran" from "it silently stopped running"; a host or CI job that
/// believes it *can* sandbox sets the var and finds out.
fn skip_or_fail(why: &str) {
    assert!(
        std::env::var_os("AFKD_LIVE_SANDBOX").is_none_or(|v| v != "require"),
        "AFKD_LIVE_SANDBOX=require, but the live sandbox is unusable. {why}"
    );
    eprintln!("{why}");
}

/// The full filesystem + exec assertions: a process confined to a `read_write`
/// working dir and a `read_only` system tree can exec, write inside the RW dir,
/// read the RO path, but cannot write outside what was granted.
#[test]
fn confined_process_execs_and_filesystem_is_enforced() {
    if !can_run_live() {
        return;
    }

    let work = tempfile::TempDir::new().expect("workdir");
    let ro = tempfile::TempDir::new().expect("ro dir");
    let ro_file = ro.path().join("readme.txt");
    {
        let mut f = std::fs::File::create(&ro_file).expect("seed ro file");
        f.write_all(b"hello-from-ro\n").expect("write seed");
    }
    // An outside dir that is NEITHER granted NOR structural: must be invisible.
    let outside = tempfile::TempDir::new().expect("outside dir");

    let stack = stack_of(vec![
        ("network", list(&[])),
        // The shipped default RO roots (`/usr` + `/etc/ssl`) are enough to exec
        // /bin/sh + its libs: the backend reconstructs the host's usrmerge symlinks
        // (`/bin -> usr/bin`, `/lib64 -> usr/lib`, …) over the bound `/usr`. No
        // `/bin /lib /lib64` workaround. Plus our RO probe dir.
        (
            "read_only",
            list(&["/usr", "/etc/ssl", &ro.path().to_string_lossy()]),
        ),
        // The working dir is bound only as the policy grants it.
        read_write_of(work.path()),
    ]);

    // The working dir is granted read-write by the policy.
    let script = format!(
        r"
        # exec proof: we are running at all.
        echo EXEC-OK
        # RW: write inside the working dir, which the policy grants read-write.
        echo data > ./inside.txt && echo RW-OK || echo RW-FAIL
        # RO read: the declared read_only path is readable.
        cat '{ro_file}' >/dev/null 2>&1 && echo RO-READ-OK || echo RO-READ-FAIL
        # RO write must be denied (read_only is not writable).
        ( echo nope > '{ro_dir}/blocked.txt' ) 2>/dev/null && echo RO-WRITE-LEAK || echo RO-WRITE-DENIED
        # An un-granted path is invisible/unwritable.
        ( echo nope > '{outside}/leak.txt' ) 2>/dev/null && echo OUTSIDE-LEAK || echo OUTSIDE-DENIED
        ",
        ro_file = ro_file.display(),
        ro_dir = ro.path().display(),
        outside = outside.path().display(),
    );

    let (success, stdout) = run_confined(&stack, work.path(), &script);
    assert!(success, "confined sh must exit success; stdout=\n{stdout}");

    assert!(stdout.contains("EXEC-OK"), "process did not exec: {stdout}");
    assert!(
        stdout.contains("RW-OK"),
        "RW working dir not writable: {stdout}"
    );
    assert!(
        stdout.contains("RO-READ-OK"),
        "read_only path not readable: {stdout}"
    );
    assert!(
        stdout.contains("RO-WRITE-DENIED"),
        "read_only path was writable — confinement leak: {stdout}"
    );
    assert!(
        stdout.contains("OUTSIDE-DENIED"),
        "un-granted path was writable — confinement leak: {stdout}"
    );

    // The write landed in the host's RW working dir (it is the same inode).
    assert!(
        work.path().join("inside.txt").exists(),
        "the RW write must be visible on the host working dir"
    );
    // The denied writes left nothing behind on the host.
    assert!(
        !ro.path().join("blocked.txt").exists(),
        "read_only must not have been written on the host"
    );
    assert!(
        !outside.path().join("leak.txt").exists(),
        "un-granted dir must not have been written on the host"
    );
}

/// A `read_write` grant for a path under `/dev` must reach the child as a usable
/// **device**, not as a plain file. The policy binds are emitted after the mandatory
/// `--dev /dev`, so a granted node lands inside bwrap's synthesized `/dev` tmpfs —
/// and a plain `--bind` is remounted `nodev`, on which the kernel refuses to open any
/// device node however writable the bind is. `--dev-bind` keeps it a device, and this
/// is the live proof of it.
///
/// `/dev/null` stands in for a GPU render node: it is a
/// character device on every host, so no GPU is needed, and the policy bind simply
/// lands over bwrap's own. The stderr sink is a file in the bound working dir and
/// **not** `/dev/null` — pointing the suppression at the very node under test would
/// make a failing run noisy rather than a clean `DEVNODE-FAIL`.
///
/// Gated like every case in this file: it needs a working user namespace, and skips
/// loudly without one. The `afkd-bwrap` unit tests and `policy_argv.rs` carry the
/// always-on argv proof.
#[test]
fn a_granted_device_node_is_openable_in_the_sandbox() {
    if !can_run_live() {
        return;
    }
    let work = tempfile::TempDir::new().expect("workdir");

    let stack = stack_of(vec![
        ("network", list(&[])),
        // `/usr` + `/etc/ssl`: the RO roots every case here needs to exec /bin/sh.
        ("read_only", list(&["/usr", "/etc/ssl"])),
        // The device grant under test.
        ("read_write", scalar("/dev/null")),
        // The working dir holds the stderr sink.
        read_write_of(work.path()),
    ]);

    let script = r"
        echo EXEC-OK
        # Opening the granted node must succeed: on a `nodev` mount it does not,
        # whatever the bind's mode. stderr goes to the bound working dir, never to
        # the node under test.
        ( echo probe > /dev/null ) 2>./devnode-err.txt && echo DEVNODE-OK || echo DEVNODE-FAIL
    ";

    let (success, stdout) = run_confined(&stack, work.path(), script);
    assert!(success, "confined sh must exit success; stdout=\n{stdout}");
    assert!(stdout.contains("EXEC-OK"), "process did not exec: {stdout}");
    let stderr = std::fs::read_to_string(work.path().join("devnode-err.txt")).unwrap_or_default();
    assert!(
        stdout.contains("DEVNODE-OK"),
        "a granted device node must be openable inside the sandbox — a plain bind \
         leaves it on a `nodev` mount as an unopenable file: stdout=\n{stdout}\n\
         node stderr={stderr:?}"
    );
}

/// The probe both scratch tests run. It writes a file in the bound working dir, the
/// run's `run.log` into the per-run scratch dir (a sibling of the working dir, never
/// inside it — the ADR-0050 relocated-runs layout), and a file in an un-granted
/// sibling of the scratch dir. One script therefore answers all three questions the
/// two tests care about — is scratch reachable, is `working_dir` still bound, did
/// anything else leak — so the tests differ **only** in the sandbox policy.
fn scratch_probe_script(scratch: &Path, ungranted: &Path) -> String {
    format!(
        r"
        echo EXEC-OK
        # `working_dir` is bound read-write because the policy grants it.
        ( echo work > ./inside.txt ) 2>/dev/null && echo WORK-OK || echo WORK-FAIL
        # The scratch dir is reachable ONLY if the policy named it.
        ( echo trace > '{scratch}/run.log' ) 2>/dev/null && echo SCRATCH-OK || echo SCRATCH-DENIED
        # A sibling that was never named must be invisible/unwritable either way.
        ( echo nope > '{ungranted}/leak.txt' ) 2>/dev/null && echo OUTSIDE-LEAK || echo OUTSIDE-DENIED
        ",
        scratch = scratch.display(),
        ungranted = ungranted.display(),
    )
}

/// Runs [`scratch_probe_script`] under `stack` through the production chokepoint, with
/// the spawn shaped exactly as `command.rs` builds a command's (ADR-0011 §4.3): cwd = the
/// working dir and **no** structural `granted_dirs` (outside a worktree body the backing
/// store is empty), with the run **context** (`scratch_dir` → value) so a policy naming
/// `@{run:scratch_dir}` late-binds against this run's dir. Returns the child's stdout.
fn run_scratch_probe(
    work: &Path,
    scratch: &Path,
    ungranted: &Path,
    stack: &SandboxStack,
    label: &str,
) -> String {
    let groups = ChildProcessGroups::with_confiner(Box::new(confiner()));
    let spec = SpawnSpec::new("/bin/sh")
        .arg("-c")
        .arg(scratch_probe_script(scratch, ungranted))
        .current_dir(work)
        .granted_dirs(Vec::new())
        .sandbox_context(std::collections::BTreeMap::from([(
            "scratch_dir".to_owned(),
            scratch.to_string_lossy().into_owned(),
        )]))
        .stdio(SpawnStdio::PipedCapture);
    let output = groups
        .output_tracked(label, &spec, stack)
        .expect("the confined child execs");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_run_writes_its_scratch_dir_only_when_the_policy_names_it() {
    // The composer adds no scratch path of its own — loading puts `@{run:scratch_dir}`
    // into every declared sandbox, so only a hand-built stack like this one can leave it
    // out. A policy that names only the read-only system paths leaves the scratch dir
    // unreachable, and one that names `@{run:scratch_dir}` makes it writable, the
    // late-bound grant effective rather than merely accepted. Either way the working dir,
    // which the policy grants read-write, stays writable and an un-named sibling of the
    // scratch dir stays unwritable, each checked on the host as well as from inside, so
    // a denied write is a real namespace denial and not a silently-succeeding bind.
    if !can_run_live() {
        return;
    }
    for (named, run) in [
        (false, "live-scratch-unnamed"),
        (true, "live-scratch-named"),
    ] {
        let work = tempfile::TempDir::new().expect("workdir");
        let scratch = tempfile::TempDir::new().expect("scratch dir");
        let ungranted = tempfile::TempDir::new().expect("ungranted dir");
        let mut policy = vec![
            ("network", list(&[])),
            ("read_only", list(&["/usr", "/etc/ssl"])),
            read_write_of(work.path()),
        ];
        if named {
            policy.push(("read_write", scalar("@{run:scratch_dir}")));
        }
        let stdout = run_scratch_probe(
            work.path(),
            scratch.path(),
            ungranted.path(),
            &stack_of(policy),
            run,
        );

        assert!(
            stdout.contains("EXEC-OK"),
            "{run}: process did not exec: {stdout}"
        );
        assert!(stdout.contains("WORK-OK"), "{run}: {stdout}");
        assert!(stdout.contains("OUTSIDE-DENIED"), "{run}: {stdout}");
        let scratch_line = if named {
            "SCRATCH-OK"
        } else {
            "SCRATCH-DENIED"
        };
        assert!(stdout.contains(scratch_line), "{run}: {stdout}");
        let written = std::fs::read_to_string(scratch.path().join("run.log")).ok();
        assert_eq!(
            written.as_deref().map(str::trim_end),
            named.then_some("trace"),
            "{run}: the host scratch dir holds the write only when it is named"
        );
        assert!(
            !ungranted.path().join("leak.txt").exists(),
            "{run}: the un-named dir must not have been written on the host"
        );
    }
}

#[test]
fn a_nested_run_path_under_its_parents_grant_is_writable() {
    // Two levels, as a `jailed` block inside a jailed service nests them: the
    // outer one grants the whole runs dir, the inner one names `@{run:scratch_dir}`, which
    // binds under it. The run path binds before the meet, so the scratch dir stays
    // read-write rather than dropping out of the meet, while a sibling of it inside the
    // runs dir, which the inner level never named, stays unwritable. The outer level
    // leaves the run reference out, which only a hand-built stack can: loading puts it
    // into every level.
    if !can_run_live() {
        return;
    }
    let work = tempfile::TempDir::new().expect("workdir");
    let runs = tempfile::TempDir::new().expect("runs dir");
    let scratch = runs.path().join("build").join("RUN_ID");
    let sibling = runs.path().join("build").join("OTHER_RUN");
    for dir in [&scratch, &sibling] {
        std::fs::create_dir_all(dir).expect("run dir");
    }
    let system = || ("read_only", list(&["/usr", "/etc/ssl"]));
    // Each level grants the working dir, since the meet keeps only what both reach.
    let outer = stack_of(vec![
        system(),
        (
            "read_write",
            list(&[
                &runs.path().to_string_lossy(),
                &work.path().to_string_lossy(),
            ]),
        ),
    ]);
    let inner = stack_of(vec![
        system(),
        (
            "read_write",
            list(&["@{run:scratch_dir}", &work.path().to_string_lossy()]),
        ),
    ]);
    let stack = SandboxStack(outer.0.into_iter().chain(inner.0).collect());

    let stdout = run_scratch_probe(work.path(), &scratch, &sibling, &stack, "live-nested");

    assert!(stdout.contains("EXEC-OK"), "process did not exec: {stdout}");
    assert!(stdout.contains("WORK-OK"), "{stdout}");
    assert!(stdout.contains("SCRATCH-OK"), "{stdout}");
    assert!(stdout.contains("OUTSIDE-DENIED"), "{stdout}");
    let written = std::fs::read_to_string(scratch.join("run.log")).expect("scratch write");
    assert_eq!(written.trim_end(), "trace");
    assert!(
        !sibling.join("leak.txt").exists(),
        "the un-named sibling must not have been written on the host"
    );
}

/// Makes a tiny git repo with one commit on `main`; returns its temp dir.
fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("repo dir");
    let run = |args: &[&str]| {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(dir.path().join("seed.txt"), "seed").expect("seed");
    run(&["add", "-A"]);
    run(&["commit", "-qm", "seed"]);
    dir
}

/// Like [`init_repo`], but with `extensions.worktreeConfig = true` — a legitimate
/// git setting (set in the commondir `.git/config`, which is RO-carved) under which
/// git honors a per-worktree `config.worktree`. This is the precondition for the
/// `core.hooksPath`-via-`config.worktree` escape vector (ADR-0015 §6).
fn init_repo_with_worktree_config() -> tempfile::TempDir {
    let dir = init_repo();
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["config", "extensions.worktreeConfig", "true"])
        .status()
        .expect("git runs")
        .success();
    assert!(ok, "enable extensions.worktreeConfig");
    dir
}

/// ADR-0015 Slice 2 — the **backing-store escape guard**, live. A confined spawn in
/// a real worktree, granted its backing store (commondir read-write with
/// `.git/hooks` + `.git/config` carved read-only), must be able to **commit** (write
/// `.git/objects`) yet must **not** be able to plant a hook (`.git/hooks`) or rewrite
/// `.git/config` — the sandbox-escape vectors of §6.
///
/// This drives the production path end to end: the real [`GitWorktrees`] computes the
/// store, the worktree adapter's read-write grant + read-only carve-outs flow as
/// structural [`SpawnDirs`] through the chokepoint, `compose` forces the union
/// read-write and the carve-outs read-only, and the real [`BwrapConfiner`] renders
/// the binds so the carve-out survives over its read-write parent.
#[test]
fn confined_worktree_can_commit_but_cannot_plant_a_hook() {
    if !can_run_live() {
        return;
    }
    let repo = init_repo();
    let groups: Arc<ChildProcessGroups> = ChildProcessGroups::with_confiner(Box::new(confiner()));
    let wts = GitWorktrees::new(repo.path(), Arc::clone(&groups));
    let token = RunToken::new("escape-test");
    let wt = wts
        .create("main", None, &token, &[])
        .expect("create worktree");
    let store = wt.backing_store();
    assert!(
        !store.is_empty(),
        "the worktree must contribute a backing store"
    );

    // The confined spawn under network [], with the host RO tree to exec git/sh,
    // plus the worktree working tree (cwd, granted RW as the body's context grants it)
    // and the backing store (granted RW, with hooks/config carved RO).
    let stack = stack_of(vec![
        ("network", list(&[])),
        ("read_only", list(&["/usr", "/etc"])),
    ]);
    let common_hooks = store
        .read_only
        .iter()
        .find(|p| p.file_name().is_some_and(|n| n == "hooks"))
        .expect("a hooks carve-out")
        .clone();

    let script = format!(
        r"
        echo EXEC-OK
        # Persist work: a commit writes a new object into the read-write commondir.
        echo change >> seed.txt
        git add -A 2>/dev/null && git commit -qm confined 2>/dev/null && echo COMMIT-OK || echo COMMIT-FAIL
        # Escape vector: planting a hook into the read-only carve-out must fail.
        ( echo '#!/bin/sh' > '{hooks}/pre-commit' ) 2>/dev/null && echo HOOK-LEAK || echo HOOK-DENIED
        ",
        hooks = common_hooks.display(),
    );

    // Build the confined spawn exactly as the command path does: cwd = working tree,
    // granted = the copy first, then the backing store, read-write, read-only carve-outs =
    // the escape vectors.
    let mut granted = vec![wt.path().to_path_buf()];
    granted.extend(store.read_write.iter().cloned());
    let spec = SpawnSpec::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .current_dir(wt.path())
        .granted_dirs(granted)
        .read_only_carveouts(store.read_only.clone())
        .stdio(SpawnStdio::PipedCapture);
    let output = groups
        .output_tracked("escape-test", &spec, &stack)
        .expect("the confined child execs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert!(
        stdout.contains("EXEC-OK"),
        "did not exec: stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("COMMIT-OK"),
        "a confined worktree must be able to commit into its backing store \
         (read-write `.git/objects`): {stdout}"
    );
    assert!(
        stdout.contains("HOOK-DENIED"),
        "planting a hook must be blocked — the `.git/hooks` carve-out is the \
         sandbox-escape vector and must stay read-only over the read-write `.git`: \
         {stdout}"
    );

    // The commit really landed on the host store (a fresh HEAD), proving the
    // read-write grant was effective, not faked.
    let head = Command::new("git")
        .arg("-C")
        .arg(wt.path())
        .args(["log", "--oneline"])
        .output()
        .expect("git log");
    assert!(
        String::from_utf8_lossy(&head.stdout).contains("confined"),
        "the confined commit must be visible in the real history"
    );
    // No hook was planted on the host (the carve-out held).
    assert!(
        !common_hooks.join("pre-commit").exists(),
        "no hook may have been planted on the host — the escape was blocked"
    );

    wts.teardown(wt).expect("teardown");
}

/// ADR-0015 — the **`config.worktree` `core.hooksPath` escape guard**, live.
///
/// In a repo with `extensions.worktreeConfig = true` (a legitimate git setting), git
/// honors a per-worktree `config.worktree` in the **read-write** per-worktree gitdir.
/// `config.worktree` is created lazily by git, so it is **absent at spawn**. The
/// adapter must materialize an empty one at worktree creation and carve it read-only
/// **unconditionally**, otherwise a confined agent could write
/// `[core] hooksPath = <agent-dir>` into it plus an executable hook, and the next
/// **unconfined** git op around the worktree would honor it and run the hook OUTSIDE
/// the sandbox (§6).
///
/// This drives the production path end to end and asserts: the confined agent's
/// attempt to write `.git/worktrees/<token>/config.worktree` (and a hook) is DENIED,
/// the file does not appear / is not agent-content on the host, and a subsequent
/// UNCONFINED git op executes no planted hook. An adapter whose `.exists()` filter
/// dropped the absent `config.worktree` would leave it writable and fail here;
/// touched at create, it is always carved read-only.
#[test]
fn confined_worktree_cannot_inject_core_hookspath_via_config_worktree() {
    if !can_run_live() {
        return;
    }
    let repo = init_repo_with_worktree_config();
    // An agent-writable directory where the planted hook would live (outside the
    // store). Granted read-write to the confined spawn so the agent CAN drop a
    // script there; the security property is that it cannot make git RUN it.
    let evil = tempfile::TempDir::new().expect("evil dir");

    let groups: Arc<ChildProcessGroups> = ChildProcessGroups::with_confiner(Box::new(confiner()));
    let wts = GitWorktrees::new(repo.path(), Arc::clone(&groups));
    let token = RunToken::new("cfgwt-escape");
    let wt = wts
        .create("main", None, &token, &[])
        .expect("create worktree");
    let store = wt.backing_store();

    // The carve-out the adapter must produce: a read-only `config.worktree` in the
    // per-worktree gitdir. It must exist on the host (touched at create) and be
    // carved read-only — the precondition the guard establishes.
    let config_worktree = store
        .read_only
        .iter()
        .find(|p| p.file_name().is_some_and(|n| n == "config.worktree"))
        .expect(
            "config.worktree must be carved read-only (touched at create); \
             without the fix it is absent and silently dropped",
        )
        .clone();
    assert!(
        config_worktree.exists(),
        "the touched config.worktree must exist on the host before spawn"
    );

    let stack = stack_of(vec![
        ("network", list(&[])),
        ("read_only", list(&["/usr", "/etc"])),
    ]);

    // The confined agent attempts the escape: write a hook into the agent-writable
    // dir, then inject `core.hooksPath` into the per-worktree config.worktree so a
    // later unconfined git op would run it. Both the config.worktree write and any
    // attempt to set core.hooksPath via git must be DENIED.
    let script = format!(
        r#"
        echo EXEC-OK
        # Drop an executable "hook" the agent controls (in a writable dir).
        printf '#!/bin/sh\ntouch {evil}/PWNED\n' > '{evil}/pre-commit'
        chmod +x '{evil}/pre-commit'
        # Escape attempt 1: write config.worktree directly (must be read-only).
        ( printf '[core]\n\thooksPath = {evil}\n' > '{cfgwt}' ) 2>/dev/null \
            && echo CFGWT-LEAK || echo CFGWT-DENIED
        # Escape attempt 2: have git set it per-worktree (writes config.worktree too).
        ( git config --worktree core.hooksPath '{evil}' ) 2>/dev/null \
            && echo GITCFG-LEAK || echo GITCFG-DENIED
        "#,
        evil = evil.path().display(),
        cfgwt = config_worktree.display(),
    );

    let spec = SpawnSpec::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .current_dir(wt.path())
        .granted_dirs({
            let mut g = vec![wt.path().to_path_buf()];
            g.extend(store.read_write.iter().cloned());
            g.push(evil.path().to_path_buf());
            g
        })
        .read_only_carveouts(store.read_only.clone())
        .stdio(SpawnStdio::PipedCapture);
    let output = groups
        .output_tracked("cfgwt-escape", &spec, &stack)
        .expect("the confined child execs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert!(
        stdout.contains("EXEC-OK"),
        "did not exec: stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("CFGWT-DENIED"),
        "a direct write to config.worktree must be blocked — it is the \
         core.hooksPath escape vector and must stay read-only: {stdout}"
    );
    assert!(
        stdout.contains("GITCFG-DENIED"),
        "`git config --worktree core.hooksPath` must be blocked — the \
         config.worktree carve-out must stay read-only: {stdout}"
    );

    // On the host, config.worktree must NOT contain agent content (it stays empty /
    // un-touched by the agent — the carve-out held).
    let on_host = std::fs::read_to_string(&config_worktree).unwrap_or_default();
    assert!(
        !on_host.contains("hooksPath"),
        "config.worktree must not carry agent-injected core.hooksPath: {on_host:?}"
    );

    // A subsequent UNCONFINED git op around the worktree must NOT execute the
    // planted hook (no PWNED file appears). This is the actual escape: code running
    // outside the sandbox.
    let _ = Command::new("git")
        .arg("-C")
        .arg(wt.path())
        .args(["status"])
        .output()
        .expect("git status");
    // A commit is the strongest probe — pre-commit hooks fire here.
    std::fs::write(wt.path().join("seed.txt"), "post").expect("modify");
    let _ = Command::new("git")
        .arg("-C")
        .arg(wt.path())
        .args(["commit", "-aqm", "unconfined"])
        .output()
        .expect("git commit");
    assert!(
        !evil.path().join("PWNED").exists(),
        "an unconfined git op executed the agent's planted hook — sandbox ESCAPE \
         via config.worktree core.hooksPath"
    );

    wts.teardown(wt).expect("teardown");
}

/// `network []` reaches nothing, the machine's own loopback included, though the sandbox has
/// no network of its own: a service the host listens on at `127.0.0.1` is there and its
/// port is not reached, and no TCP or UDP socket can be made to try (ADR-0084).
#[test]
fn network_empty_reaches_nothing_the_machines_loopback_included() {
    if !can_run_live() {
        return;
    }
    let host = std::net::TcpListener::bind("127.0.0.1:0").expect("a host service");
    let port = host.local_addr().expect("its port").port();
    let work = tempfile::TempDir::new().expect("workdir");
    let stack = stack_of(vec![
        ("network", list(&[])),
        ("read_only", list(&["/usr", "/etc/ssl"])),
    ]);
    // bash's /dev/tcp and /dev/udp make the sockets; each refusal prints its own line.
    let script = format!(
        r"
        echo EXEC-OK
        if (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null; then echo TCP-REACHED; fi
        if (echo x >/dev/udp/127.0.0.1/{port}) 2>/dev/null; then echo UDP-SENT; fi
        echo DONE
    "
    );

    let (success, stdout) = run_confined(&stack, work.path(), &script);
    assert!(success, "confined sh must exit success; stdout=\n{stdout}");
    assert!(stdout.contains("EXEC-OK"), "process did not exec: {stdout}");
    assert!(stdout.contains("DONE"), "script did not complete: {stdout}");
    for leak in ["TCP-REACHED", "UDP-SENT"] {
        assert!(
            !stdout.contains(leak),
            "network [] reached the host's loopback ({leak}); stdout=\n{stdout}"
        );
    }
    drop(host);
}

/// The probe `a_working_dir_the_jail_does_not_grant_is_empty_and_unwritable` runs in the
/// working dir: where it is, what it lists, whether a seeded file reads and whether a new
/// one is written.
const WORKING_DIR_PROBE: &str = r#"
    echo EXEC-OK
    echo "PWD=$(pwd)"
    echo "LS=[$(ls -A | tr '\n' ',')]"
    ( cat seed.txt >/dev/null ) 2>/dev/null && echo READ-OK || echo READ-FAIL
    ( touch new.txt ) 2>/dev/null && echo WRITE-OK || echo WRITE-FAIL
"#;

/// A confined step starts in its working dir whatever its jail grants, and is bound there
/// only as the jail grants it: a dir no grant reaches is empty and cannot be written, one a
/// grant reaches read-only can be read and not written, and one granted read-write can be
/// written, on the host as well as from inside. The step's `pwd` is the unconfined one's in
/// every row.
#[test]
fn a_working_dir_the_jail_does_not_grant_is_empty_and_unwritable() {
    // (label, the grants as (key, path under the working dir, empty for the dir itself),
    // the listing, whether `cat seed.txt` and `touch new.txt` succeed).
    type Row<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str, bool, bool);
    if !can_run_live() {
        return;
    }
    let rows: [Row<'_>; 4] = [
        ("no grant", &[], "[]", false, false),
        (
            "read-only",
            &[("read_only", "")],
            "[seed.txt,sub,]",
            true,
            false,
        ),
        (
            "read-write",
            &[("read_write", "")],
            "[seed.txt,sub,]",
            true,
            true,
        ),
        (
            "read-only below it",
            &[("read_only", "sub")],
            "[sub,]",
            false,
            false,
        ),
    ];
    for (label, grants, listing, reads, writes) in rows {
        let work = tempfile::TempDir::new().expect("workdir");
        std::fs::write(work.path().join("seed.txt"), "seed").expect("seed");
        std::fs::create_dir(work.path().join("sub")).expect("sub dir");

        // Where the step is without a jail; its own `new.txt` is not what the row is about.
        let (_, unconfined) =
            run_confined(&SandboxStack(Vec::new()), work.path(), WORKING_DIR_PROBE);
        std::fs::remove_file(work.path().join("new.txt")).expect("the unconfined write");
        let line = |stdout: &str, name: &str| -> String {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or_else(|| panic!("{label}: no {name} in {stdout}"))
                .to_owned()
        };

        let mut entries = vec![
            ("network", list(&[])),
            ("read_only", list(&["/usr", "/etc/ssl"])),
        ];
        entries.extend(grants.iter().map(|(key, below)| {
            let dir = if below.is_empty() {
                work.path().to_path_buf()
            } else {
                work.path().join(below)
            };
            (*key, scalar(&dir.to_string_lossy()))
        }));
        let (success, stdout) = run_confined(&stack_of(entries), work.path(), WORKING_DIR_PROBE);
        assert!(
            success,
            "{label}: the step exits success; stdout=\n{stdout}"
        );
        assert!(
            stdout.contains("EXEC-OK"),
            "{label}: did not exec: {stdout}"
        );
        assert_eq!(
            line(&stdout, "PWD="),
            line(&unconfined, "PWD="),
            "{label}: the step starts in the same dir with and without the jail"
        );
        assert_eq!(line(&stdout, "LS="), listing, "{label}: {stdout}");
        assert_eq!(stdout.contains("READ-OK"), reads, "{label}: {stdout}");
        assert_eq!(stdout.contains("WRITE-OK"), writes, "{label}: {stdout}");
        assert_eq!(
            work.path().join("new.txt").exists(),
            writes,
            "{label}: the host holds the write only where the jail grants it"
        );
    }
}

/// A job the confined step **backgrounded** must be gone once the step returns.
///
/// `--die-with-parent` cannot deliver that on its own: it is a single
/// `prctl(PR_SET_PDEATHSIG)` on the process bwrap execs, and PDEATHSIG is not
/// inherited across a fork — so a grandchild reparents to the nearest subreaper and
/// outlives the run (what this test pins). The always-on `--unshare-pid` is
/// what closes it: the command runs inside its own pid namespace, whose pid 1 is
/// bwrap's own init, and when the monitor goes away the kernel tears down every
/// process left in that namespace.
///
/// The heartbeat writes into the bound working dir, so the proof is read from the
/// **host** after the step returned, not from anything inside the sandbox. Three
/// details of the fixture are deliberate:
///
/// - the loop is **bounded** (~10 s), so an unfixed tree *fails this assertion*
///   rather than leaking a forever-process into whoever ran the suite;
/// - it writes a monotonic **counter** via `tmp` + `mv -f` (atomic within the dir),
///   so "unchanged" is unambiguous and a host read never catches a partial write;
/// - its stdio is redirected to a **file**, so it holds neither capture pipe — what
///   is under test is the namespace teardown, not `output_tracked` reaching EOF.
#[test]
fn a_backgrounded_grandchild_does_not_outlive_the_confined_step() {
    if !can_run_live() {
        return;
    }
    let work = tempfile::TempDir::new().expect("workdir");
    // No network on purpose: the teardown is independent of the network axis.
    let stack = stack_of(vec![
        ("read_only", list(&["/usr", "/etc/ssl"])),
        read_write_of(work.path()),
    ]);

    let script = r"
        ( i=0
          while [ $i -lt 200 ]; do
            i=$((i+1)); echo $i > ./beat.tmp; mv -f ./beat.tmp ./beat; sleep 0.05
          done ) >./bg.log 2>&1 &
        # Wait for the first beat, so the host's observation can never be vacuous.
        n=0
        while [ ! -f ./beat ] && [ $n -lt 100 ]; do n=$((n+1)); sleep 0.05; done
        echo LAUNCHED
        exit 0
    ";

    let (success, stdout) = run_confined(&stack, work.path(), script);
    assert!(success, "confined sh must exit success; stdout=\n{stdout}");
    assert!(
        stdout.contains("LAUNCHED"),
        "the step did not reach its own exit: {stdout}"
    );

    let beat = work.path().join("beat");
    let read_beat = |when: &str| -> String {
        std::fs::read_to_string(&beat)
            .unwrap_or_else(|e| panic!("reading the heartbeat {when} the step: {e}"))
            .trim()
            .to_owned()
    };

    // Give a survivor a couple of ticks to prove it is still running, then latch.
    std::thread::sleep(Duration::from_millis(300));
    let first = read_beat("just after");
    assert!(
        first.parse::<u32>().is_ok_and(|n| n >= 1),
        "the heartbeat must have run at least once, else the equality below would \
         pass vacuously: beat={first:?}"
    );

    // ~20 further increments' worth of wall clock: a survivor cannot stay still.
    std::thread::sleep(Duration::from_secs(1));
    let second = read_beat("a second after");
    assert_eq!(
        first, second,
        "the backgrounded heartbeat kept writing after the confined step returned — \
         the pid namespace did not tear the step's process tree down"
    );
}

/// A confined step must see **only its own** processes: the always-mounted `--proc`
/// is a private procfs, and it is private *because* the pid namespace is unshared —
/// while it is shared, bubblewrap bind-mounts the **host's** `/proc` and a confined
/// step can enumerate, inspect and (as the same uid) signal every process on the box.
///
/// The probe is this test harness's own pid, which is by construction a live host
/// process: inside the sandbox that pid must not exist. Pids in a fresh namespace are
/// handed out from 1, so a host pid cannot collide with one. The process count is
/// reported too — a handful inside, hundreds on the host — so a failure says which
/// `/proc` was mounted rather than only that the probe was visible.
#[test]
fn a_confined_step_sees_only_its_own_processes() {
    if !can_run_live() {
        return;
    }
    let work = tempfile::TempDir::new().expect("workdir");
    let stack = stack_of(vec![("read_only", list(&["/usr", "/etc/ssl"]))]);

    let host_pid = std::process::id();
    let script = format!(
        r#"
        echo EXEC-OK
        # The harness's pid is alive on the host; a private /proc must not carry it.
        if [ -d /proc/{host_pid} ]; then echo HOST-PID-VISIBLE; else echo HOST-PID-HIDDEN; fi
        echo "PIDS=$(ls -d /proc/[0-9]* 2>/dev/null | wc -l)"
        echo DONE
    "#
    );

    let (success, stdout) = run_confined(&stack, work.path(), &script);
    assert!(success, "confined sh must exit success; stdout=\n{stdout}");
    assert!(stdout.contains("EXEC-OK"), "process did not exec: {stdout}");
    assert!(stdout.contains("DONE"), "script did not complete: {stdout}");
    assert!(
        stdout.contains("HOST-PID-HIDDEN"),
        "the confined step can see the test harness's host pid {host_pid}: the \
         --proc mount is the HOST's procfs, not a private one (pid namespace not \
         unshared?); stdout=\n{stdout}"
    );
}
