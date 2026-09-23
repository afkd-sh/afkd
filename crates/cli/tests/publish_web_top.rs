//!
//! afkd cannot install a subdirectory of a monorepo (its git leg wants the manifest at the
//! clone root), so the mirror is not a thing afkd fetches — it is the thing a release is
//! built from. What that makes load-bearing is narrow and testable: the mirror carries the
//! **whole current plugin and nothing else**, a file dropped here is dropped there, the
//! executable bit survives, and running it twice is a no-op the second time.
//!
//! The destructive step is a `rm -rf` derived from `$1`, so the guards get their own leg:
//! a destination that is not a git work tree, one pointing at some other repository, and a
//! dirty one must each refuse **and leave the directory's contents untouched**.
//!
//! Modelled on `sweep.rs`, this repo's precedent for testing a `tools/` script. Gated on
//! `git`, which the script needs and a bare CI image may not have.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::git_available;
use tempfile::TempDir;

/// The absolute path to `tools/publish-web-top` (workspace-root `tools/`, from the `cli`
/// crate's manifest dir). Breaks loudly if the tool moves rather than passing.
fn publish_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/publish-web-top")
}

/// The shipped plugin tree the mirror is downstream of.
fn plugin_root() -> PathBuf {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/@afkd/web-top");
    std::fs::canonicalize(root).expect("the shipped relay resolves")
}

/// The mirror's copy of it.
fn mirrored(dst: &Path) -> PathBuf {
    dst.join("@afkd").join("web-top")
}

/// Run the script against `dst`, as stdout, stderr and exit code.
fn publish(dst: &Path) -> (String, String, Option<i32>) {
    let out = Command::new(publish_script())
        .arg(dst)
        .output()
        .expect("run tools/publish-web-top");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// One `git` invocation in `dir`, silenced, asserting it succeeded.
fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok, "git {args:?} failed");
}

/// `git` in `dir`, as trimmed stdout — the read half.
fn git_out(dir: &Path, args: &[&str]) -> String {
    // `core.quotePath=false` because this file reads **paths** out of git, and git's default
    // is to C-quote any that holds a non-ASCII byte — which the plugin's own recorded run
    // corpus does (`fixtures/runs*/ops__監視/…`). Quoting is git's display form, not the path,
    // and an assertion that compared against it would be asserting about the display.
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.quotePath=false"])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A throwaway stand-in for `afkd-sh/afkd-plugins`: a git repository whose `origin` spells
/// the mirror, with the root `README.md` it really carries already committed.
///
/// The remote is the SSH spelling on purpose — the script matches the substring, and every
/// push to the real mirror goes over SSH, so that is the spelling it meets in practice.
fn mirror() -> TempDir {
    let dir = TempDir::new().expect("a mirror checkout");
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["config", "user.email", "e2e@example.com"]);
    git(dir.path(), &["config", "user.name", "e2e"]);
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:afkd-sh/afkd-plugins.git",
        ],
    );
    std::fs::write(
        dir.path().join("README.md"),
        "# afkd-plugins\n\nThe PTY drift gate lives in the afkd repository; this is downstream.\n",
    )
    .expect("write the mirror README");
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "seed"]);
    dir
}

/// Every file under `root`, keyed by its path relative to `root`, as (bytes, executable).
///
/// Walked rather than listed: a hand-written leaf list is exactly the thing that stops
/// noticing when the plugin grows a file, which is the drift this comparison exists to see.
fn tree(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, bool)> {
    use std::os::unix::fs::PermissionsExt;
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read a directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path.strip_prefix(root).expect("under root").to_path_buf();
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            files.insert(
                rel,
                (std::fs::read(&path).expect("read"), mode & 0o111 != 0),
            );
        }
    }
    files
}

#[test]
fn the_first_run_mirrors_the_whole_plugin_and_the_second_is_a_no_op() {
    // What landed, and what
    // a second run does to it.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dst = mirror();
    let seeded = git_out(dst.path(), &["rev-parse", "HEAD"]);

    let (out, err, code) = publish(dst.path());
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        git_out(dst.path(), &["rev-list", "--count", "HEAD"]),
        "2",
        "the first run makes exactly one commit"
    );
    assert_ne!(git_out(dst.path(), &["rev-parse", "HEAD"]), seeded);
    assert!(
        out.contains("git -C") && out.contains("push"),
        "the script leaves the push to the operator and says so: {out}"
    );

    // File for file, bytes and mode — the whole 72-file tree, not a leaf list. This is what
    // stands in for reviewing a first sync that is ~90 KB of `layout.mjs` alone.
    let shipped = tree(&plugin_root());
    assert_eq!(
        tree(&mirrored(dst.path())),
        shipped,
        "the mirrored plugin is not byte-for-byte the shipped one"
    );
    assert!(
        shipped
            .get(Path::new("web-top"))
            .expect("the program ships")
            .1,
        "the fixture's own premise: `web-top` is executable here"
    );
    assert!(
        tree(&mirrored(dst.path()))
            .get(Path::new("web-top"))
            .expect("the program mirrored")
            .1,
        "…and the mirror keeps the executable bit, which the release tarball carries"
    );

    // The mirror's tracked tree is the README and the plugin. No crate, no afkd source
    // — asserted by shape rather than by naming the files we happen to fear.
    for path in git_out(dst.path(), &["ls-files"]).lines() {
        assert!(
            path == "README.md" || path.starts_with("@afkd/web-top/"),
            "the mirror tracks `{path}`, which is neither the README nor the plugin"
        );
    }
    assert!(
        git_out(dst.path(), &["ls-files"])
            .lines()
            .any(|p| p.ends_with(".mjs")),
        "the walk found the plugin at all"
    );

    // Run again, immediately: no commit, nothing staged, nothing left dirty.
    let after = git_out(dst.path(), &["rev-parse", "HEAD"]);
    let (out, err, code) = publish(dst.path());
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("already current"), "{out}{err}");
    assert_eq!(
        git_out(dst.path(), &["rev-parse", "HEAD"]),
        after,
        "the second run committed something"
    );
    assert_eq!(
        git_out(dst.path(), &["status", "--porcelain"]),
        "",
        "the second run left the mirror dirty"
    );
}

#[test]
fn the_sync_restores_a_deleted_file_and_removes_a_stray_one() {
    // The mirror is downstream, so it has to track *removals* too — a `cp` that only ever
    // adds would leave a file this repo dropped published forever, and would leave a
    // hand-edited mirror silently diverged. Both directions, in one run.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let dst = mirror();
    let (out, err, code) = publish(dst.path());
    assert_eq!(code, Some(0), "{out}{err}");

    let golden = mirrored(dst.path()).join("goldens/overview-100x30.txt");
    let kept = std::fs::read(&golden).expect("the golden screen mirrored");
    std::fs::remove_file(&golden).expect("delete the golden");
    std::fs::write(mirrored(dst.path()).join("leftover.txt"), b"stale\n").expect("plant a stray");
    git(dst.path(), &["add", "-A"]);
    git(dst.path(), &["commit", "-q", "-m", "hand-edit the mirror"]);

    let (out, err, code) = publish(dst.path());
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        std::fs::read(&golden).expect("the golden is back"),
        kept,
        "a file deleted downstream is restored from here"
    );
    assert!(
        !mirrored(dst.path()).join("leftover.txt").exists(),
        "a file that exists only downstream is removed"
    );
    assert_eq!(
        tree(&mirrored(dst.path())),
        tree(&plugin_root()),
        "the sync converges on the shipped tree"
    );
    assert_eq!(git_out(dst.path(), &["status", "--porcelain"]), "");
}

#[test]
fn every_guard_refuses_without_touching_the_destination() {
    // The script's one destructive act is `rm -rf "$dst/@afkd/web-top"`, built out of `$1`.
    // Each guard is checked by a destination that *has* a plausible-looking tree to lose:
    // refusing is only half the claim, the other half is that the tree is still there.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let plant = |dir: &Path| {
        std::fs::create_dir_all(dir.join("@afkd/web-top")).expect("mk");
        std::fs::write(dir.join("@afkd/web-top/precious.txt"), b"do not lose me\n").expect("write");
    };
    let survived = |dir: &Path| {
        assert_eq!(
            std::fs::read(dir.join("@afkd/web-top/precious.txt")).ok(),
            Some(b"do not lose me\n".to_vec()),
            "a refused run deleted the destination's contents anyway"
        );
    };

    // Not a git work tree at all.
    let loose = TempDir::new().expect("a plain directory");
    plant(loose.path());
    let (out, err, code) = publish(loose.path());
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("not a git work tree"), "{err}");
    survived(loose.path());

    // A git repository, but somebody else's.
    let stranger = mirror();
    git(
        stranger.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:afkd-sh/afkd.git",
        ],
    );
    plant(stranger.path());
    let (out, err, code) = publish(stranger.path());
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("afkd-sh/afkd-plugins") && err.contains("refusing"),
        "the refusal names the remote it wanted: {err}"
    );
    survived(stranger.path());

    // The real mirror, with an uncommitted edit that a delete-then-copy would erase.
    let dirty = mirror();
    plant(dirty.path());
    let (out, err, code) = publish(dirty.path());
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("uncommitted changes"), "{err}");
    survived(dirty.path());
    assert!(
        !dirty.path().join("@afkd/web-top/afkd-plugin.toml").exists(),
        "a refused run mirrored the plugin anyway"
    );

    // The real mirror, clean, but with no identity to commit under — a fresh clone on a
    // host with no global git config, which is exactly how this was first run. The guard
    // is checked *before* the sync so the retry meets the identity message rather than
    // guard three's, which would be about the wrong thing.
    let nameless = TempDir::new().expect("a mirror checkout");
    git(nameless.path(), &["init", "-q"]);
    git(
        nameless.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/afkd-sh/afkd-plugins.git",
        ],
    );
    plant(nameless.path());
    // Seeded with a one-off identity rather than a configured one, so the checkout is
    // *clean* — otherwise the dirty guard would answer first and this leg would prove
    // nothing about the identity one.
    git(nameless.path(), &["add", "-A"]);
    git(
        nameless.path(),
        &[
            "-c",
            "user.name=e2e",
            "-c",
            "user.email=e2e@example.com",
            "commit",
            "-q",
            "-m",
            "seed",
        ],
    );
    let (out, err, code) = Command::new(publish_script())
        .arg(nameless.path())
        // A committer identity leaks in from the environment as readily as from a config
        // file, so the leg has to deny it both ways to mean anything.
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env("HOME", nameless.path())
        .env("GIT_CONFIG_GLOBAL", nameless.path().join("no-such-config"))
        .env("GIT_CONFIG_SYSTEM", nameless.path().join("no-such-config"))
        .output()
        .map(|out| {
            (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
                out.status.code(),
            )
        })
        .expect("run tools/publish-web-top");
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("no git identity"), "{err}");
    survived(nameless.path());
    assert!(
        !nameless
            .path()
            .join("@afkd/web-top/afkd-plugin.toml")
            .exists(),
        "the identity guard ran after the sync, not before it"
    );

    // …and no argument at all is a usage error, not a guess at a checkout.
    let bare = Command::new(publish_script())
        .output()
        .expect("run tools/publish-web-top");
    assert_eq!(bare.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bare.stderr).contains("usage:"));
}
