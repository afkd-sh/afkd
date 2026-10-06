//! The real [`FileSystem`] adapter over `std::fs`.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use afkd_engine::filesystem::FileSystem;

/// A [`FileSystem`] backed by the local filesystem.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealFileSystem;

impl RealFileSystem {
    /// The real filesystem adapter.
    pub fn new() -> Self {
        Self
    }
}

impl FileSystem for RealFileSystem {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(&self, path: &Path, text: &str) -> io::Result<()> {
        write_atomic(path, text.as_bytes())
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn link_skill(&self, src: &Path, dst: &Path) -> io::Result<()> {
        // Never overwrite an existing leaf — a project's own copy of a skill
        // wins over the bundled one.
        if dst.exists() || dst.symlink_metadata().is_ok() {
            return Ok(());
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_dir_all(src, dst)
    }
}

/// The next [`write_atomic`] temp name's number, so two writes in this process never
/// share one.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Replace `path`'s whole content with `bytes`, the write behind
/// [`FileSystem::write`]: into a fresh `.{name}.afkd-{pid}-{n}.tmp` beside it, synced, then
/// renamed over it, so a reader sees the old content or the new and never half of either.
/// Any failure removes the temp file and leaves `path` as it was.
///
/// A symlink that resolves is written through, so it stays a link to the new content; a
/// dangling one is replaced like any path. An existing file keeps its permission bits, and
/// a new one gets `0o666` under the umask, as [`fs::write`] would give it. A missing
/// parent is `NotFound` and is never created; a directory is `IsADirectory`, checked
/// before any temp file is made.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let target = match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };
    if target.is_dir() {
        return Err(io::Error::from(io::ErrorKind::IsADirectory));
    }
    let Some(name) = target.file_name() else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut temp_name = OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(
        ".afkd-{}-{}.tmp",
        process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = parent.join(temp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&temp)?;
    let mut fill = || {
        if let Ok(meta) = fs::metadata(&target) {
            if meta.is_file() {
                file.set_permissions(meta.permissions())?;
            }
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, &target)
    };
    let written = fill();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Recursively copy the directory tree `src` into `dst`, creating `dst` and its
/// contents. Files go through [`fs::copy`], which **copies the source's
/// permission bits**, so a skill's executable helpers (e.g. a `*.py`/`*.sh`)
/// keep their exec bit without a manual `set_permissions`. Non-directory,
/// non-regular entries (an internal symlink, rare in a skill) fall to `fs::copy`
/// too, which follows and copies content.
///
/// One caller, skill staging above, which follows symlinks on purpose: a staged skill is
/// a real copy that points at nothing outside the scratch (ADR-0062 amendment). Moving a
/// run dir must not follow them — that is [`copy_tree_preserving_links`].
pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Recursively copy the directory tree `src` into `dst` **without following a link**:
/// the run-dir move behind [`dispose_run_dir`]. Temp and the persistent runs tree are
/// different devices by construction (tmpfs → disk), so a `rename` would fail with
/// `EXDEV` and this copy is the move.
///
/// Every entry is typed by [`fs::DirEntry::file_type`], which does not follow links. A
/// symlink is recreated verbatim — the same target text, via [`fs::read_link`] — so a
/// `node_modules/.bin` link, a venv's `lib64 -> lib` or a dangling link all arrive as
/// the links they were (following a directory link, as [`copy_dir_all`] does, fails the
/// copy outright). Directories recurse; regular files go through [`fs::copy`], which
/// keeps the permission bits. Anything else — a FIFO, a socket, a device node — is
/// skipped: it holds no content worth keeping, and `fs::copy` would block forever
/// opening a FIFO or fail on a socket, aborting the whole move.
fn copy_tree_preserving_links(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
        } else if file_type.is_dir() {
            copy_tree_preserving_links(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Dispose of a `persist_runs false` run dir at the end of its run: the one
/// implementation behind both the keyless `ServiceRunner`'s reap and a plugin trigger's
/// per-attempt dir, so the two cannot drift. Best-effort: every error is swallowed,
/// leaving at worst the dir where it already sits.
///
/// Three arms, on `clean` (the run ended well) and `keep_under` (where a kept run goes):
///
/// - **Clean** — delete, in two steps: `run_dir` goes with `remove_dir_all`, then the
///   per-service root above it goes with `remove_dir` — a strict `rmdir` that **refuses
///   a non-empty directory**, which is the whole guard. A kept sibling, or a concurrent
///   run that has already minted its own dir, leaves the root non-empty, so the removal
///   simply fails and is swallowed; no lock and no TOCTOU window. `remove_dir_all` there
///   would delete exactly those dirs.
/// - **Not clean, `keep_under` is `Some(root)`** — keep it, so a failure stays
///   debuggable: `run_dir` is sitting in volatile temp, where it dies on reboot and is not
///   where anyone looks, so it is **moved** to `<root>/<run_dir's last component>` by
///   [`copy_tree_preserving_links`], then the same two-step delete of the source. The
///   delete runs **only** if the copy succeeded, so a failure leaves the run whole in temp
///   rather than half-copied. A `run_dir` with no last component (`/`, `..`) is left
///   alone rather than inventing a destination name.
/// - **Not clean, `keep_under` is `None`** — nothing: the dir already lives where it is
///   kept.
///
/// The caller closes every handle into `run_dir` (the `run.log`/`trace.jsonl` writers)
/// first, so both transcripts are complete before they are copied or removed.
pub fn dispose_run_dir(run_dir: &Path, keep_under: Option<&Path>, clean: bool) {
    if !clean {
        let Some(root) = keep_under else {
            return;
        };
        let Some(name) = run_dir.file_name() else {
            return;
        };
        if copy_tree_preserving_links(run_dir, &root.join(name)).is_err() {
            return;
        }
    }
    remove_run_dir(run_dir);
}

/// The two-step delete both arms of [`dispose_run_dir`] end on: the run dir whole, then
/// its parent only if that left it empty.
fn remove_run_dir(run_dir: &Path) {
    let _ = fs::remove_dir_all(run_dir);
    if let Some(service_root) = run_dir.parent() {
        let _ = fs::remove_dir(service_root);
    }
}

/// The bytes an unprivileged writer can still put on the filesystem holding `path` —
/// `f_bavail * f_frsize` from `statvfs(2)`. A `path` that does not exist yet (a runs
/// tree before its first run) is measured at its nearest existing ancestor, which is on
/// the filesystem it will be created on; if none exists the error of probing `path`
/// itself surfaces.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let probe = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && matches!(p.try_exists(), Ok(true)))
        .unwrap_or(path);
    let st = nix::sys::statvfs::statvfs(probe).map_err(io::Error::from)?;
    // `fsblkcnt_t`/`c_ulong` are not `u64` on every target.
    #[allow(clippy::unnecessary_cast)]
    let free = (st.blocks_available() as u64).saturating_mul(st.fragment_size() as u64);
    Ok(free)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn exists_read_create_delete_roundtrip() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem::new();
        let file = dir.path().join("note.txt");

        assert!(!fs.exists(&file));
        std::fs::write(&file, "hello").unwrap();
        assert!(fs.exists(&file));
        assert_eq!(fs.read(&file).unwrap(), "hello");

        let nested = dir.path().join("a/b/c");
        fs.create_dir_all(&nested).unwrap();
        assert!(fs.exists(&nested));

        fs.delete(&file).unwrap();
        assert!(!fs.exists(&file));
        assert!(fs.delete(&file).is_err()); // already gone
    }

    #[test]
    fn directory_ops_roundtrip_over_std_fs() {
        // ADR-0033 §6: the directory verbs wire to `std::fs` faithfully — `is_dir`
        // discriminates, strict `create_dir`/`remove_dir` enforce parent/emptiness,
        // and `remove_dir_all` clears a non-empty tree.
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem::new();
        let sub = dir.path().join("sub");

        // create_dir over a present dir errors (already-exists); fresh succeeds.
        assert!(!fs.is_dir(&sub));
        fs.create_dir(&sub).unwrap();
        assert!(fs.is_dir(&sub));
        assert!(fs.create_dir(&sub).is_err(), "already-exists must error");
        // A missing parent makes a strict create_dir fail.
        assert!(fs.create_dir(&dir.path().join("a/b")).is_err());

        // A file is not a directory; a directory is not a regular file; and a
        // missing path is neither (`is_file`/`is_dir` split cleanly, following
        // symlinks via `Path::is_file`/`Path::is_dir`).
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(!fs.is_dir(&file));
        assert!(fs.is_file(&file));
        assert!(!fs.is_file(&sub), "a directory is not a regular file");
        let missing = dir.path().join("nope");
        assert!(!fs.is_file(&missing));
        assert!(!fs.is_dir(&missing));

        // remove_dir is strict: a non-empty dir errors, an empty one succeeds.
        std::fs::write(sub.join("child"), "y").unwrap();
        assert!(fs.remove_dir(&sub).is_err(), "non-empty rmdir must error");
        fs.remove_dir_all(&sub).unwrap();
        assert!(!fs.exists(&sub));

        let empty = dir.path().join("empty");
        fs.create_dir(&empty).unwrap();
        fs.remove_dir(&empty).unwrap();
        assert!(!fs.exists(&empty));
    }

    /// What a write leaves: multi-line, wide, quoted, with a `$` and a backtick.
    const NOTES: &str = "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n";

    /// The names in `dir`, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn write_replaces_a_whole_file_and_never_makes_a_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem::new();
        let notes = dir.path().join("notes ünï.md");

        fs.write(&notes, NOTES).unwrap();
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), NOTES);
        fs.write(&notes, "short").unwrap();
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "short");
        assert_eq!(
            listing(dir.path()),
            ["notes ünï.md"],
            "no temp file is left"
        );

        // An existing file keeps its mode; a new one gets the mode `fs::write` gives.
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o640)).unwrap();
        fs.write(&notes, NOTES).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&notes), 0o640);
        let sibling = dir.path().join("sibling");
        std::fs::write(&sibling, "x").unwrap();
        let fresh = dir.path().join("fresh");
        fs.write(&fresh, "x").unwrap();
        assert_eq!(mode(&fresh), mode(&sibling));

        let orphan = dir.path().join("gone ünï/plan ✓.md");
        let err = fs.write(&orphan, NOTES).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(
            !dir.path().join("gone ünï").exists(),
            "the parent is never made"
        );

        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("kept"), "x").unwrap();
        let err = fs.write(&sub, NOTES).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);
        assert_eq!(listing(&sub), ["kept"], "the directory is untouched");

        // Through a link, the file it points at gets the text and the link stays one.
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink("notes ünï.md", &link).unwrap();
        fs.write(&link, "through the link\n").unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(&notes).unwrap(),
            "through the link\n"
        );
        assert_eq!(
            listing(dir.path()),
            ["fresh", "link.md", "notes ünï.md", "sibling", "sub"]
        );
    }

    #[test]
    fn a_failed_write_leaves_the_old_content_and_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let notes = locked.join("notes.md");
        std::fs::write(&notes, NOTES).unwrap();
        let set_mode = |mode| {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set_mode(0o555);
        // Root writes into a read-only directory anyway, so there is no failure to see.
        let probe = locked.join("probe");
        if std::fs::write(&probe, "").is_ok() {
            std::fs::remove_file(&probe).unwrap();
            set_mode(0o755);
            return;
        }

        let written = RealFileSystem::new().write(&notes, "new\n");
        set_mode(0o755);
        assert_eq!(written.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), NOTES);
        assert_eq!(listing(&locked), ["notes.md"]);
    }

    #[test]
    fn link_skill_copies_the_tree_preserving_exec_and_never_overwrites() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem::new();
        let src = dir.path().join("skill-src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("SKILL.md"), "do a thing").unwrap();
        // An executable helper (skills ship these, e.g. a skill's `*.py`); the exec
        // bit must survive the copy or the helper silently stops running.
        let helper = src.join("helper.py");
        std::fs::write(&helper, "#!/usr/bin/env python3\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let dst = dir.path().join(".skills/my-skill");
        fs.link_skill(&src, &dst).unwrap();
        assert!(dst.exists());
        assert_eq!(
            std::fs::read_to_string(dst.join("SKILL.md")).unwrap(),
            "do a thing"
        );
        // The helper's content and exec bit both came across.
        let staged_helper = dst.join("helper.py");
        assert_eq!(
            std::fs::read_to_string(&staged_helper).unwrap(),
            "#!/usr/bin/env python3\n"
        );
        let mode = std::fs::metadata(&staged_helper)
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(
            mode & 0o111,
            0,
            "exec bit must survive the copy, got {mode:o}"
        );
        // A real copy, not a symlink (the staging dir points at nothing outside
        // the run dir).
        assert!(
            !dst.symlink_metadata().unwrap().file_type().is_symlink(),
            "staged skill must be a real directory, not a symlink"
        );

        // A second link to a different src must not overwrite the existing leaf.
        let other = dir.path().join("other-src");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("SKILL.md"), "different").unwrap();
        fs.link_skill(&other, &dst).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("SKILL.md")).unwrap(),
            "do a thing",
            "existing skill leaf must be left untouched"
        );
    }

    #[test]
    fn link_skill_propagates_a_parent_create_failure() {
        // When the leaf's parent cannot be materialized — here a regular file
        // stands where the parent directory must be — `create_dir_all(parent)?`
        // fails and the error propagates rather than a copy being planted over a
        // broken path.
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem::new();
        let src = dir.path().join("skill-src");
        std::fs::create_dir_all(&src).unwrap();

        // `blocker` is a regular file; a leaf underneath it needs `create_dir_all`
        // to make `blocker/` a directory, which fails (it is a file).
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let dst = blocker.join("my-skill");

        assert!(
            fs.link_skill(&src, &dst).is_err(),
            "a parent that cannot be created must propagate the error"
        );
        assert!(
            dst.symlink_metadata().is_err(),
            "no copy is planted when the parent create fails"
        );
    }

    #[test]
    fn link_skill_still_follows_an_internal_symlink() {
        // Skill staging copies *through* a link (ADR-0062 amendment): a staged skill is a
        // real copy that points at nothing outside the scratch. Unify it with the run-dir
        // move's link-preserving copy and this link arrives as a link.
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let src = dir.path().join("skill-src");
        std::fs::create_dir_all(&src).unwrap();
        let helper = src.join("helper.sh");
        std::fs::write(&helper, "#!/bin/sh\necho ヘルパー\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("helper.sh", src.join("alias.sh")).unwrap();

        let dst = dir.path().join(".skills/my-skill");
        RealFileSystem::new().link_skill(&src, &dst).unwrap();

        let alias = dst.join("alias.sh");
        let meta = alias.symlink_metadata().unwrap();
        assert!(
            meta.file_type().is_file(),
            "the staged alias is a real file"
        );
        assert_eq!(
            std::fs::read_to_string(&alias).unwrap(),
            "#!/bin/sh\necho ヘルパー\n"
        );
        assert_ne!(meta.permissions().mode() & 0o111, 0, "with the exec bit");
    }

    /// A kept run dir as an agent leaves it: a multi-line CJK brief, a nested dir with a
    /// wide name, and every link shape — relative to a dir, to a file, dangling, absolute.
    fn plant_run_dir(run: &Path) -> Vec<(&'static str, &'static str)> {
        std::fs::create_dir_all(run.join("sub/深い")).unwrap();
        std::fs::write(run.join("task.md"), "# 課題 🦀\n\nline two\n").unwrap();
        std::fs::write(run.join("sub/深い/file.txt"), "ネスト\n").unwrap();
        let links = vec![
            ("link_dir", "sub"),
            ("link_file", "task.md"),
            ("dangling", "does/not/exist"),
            ("abs", "/nonexistent/absolute/target"),
        ];
        for (link, target) in &links {
            std::os::unix::fs::symlink(target, run.join(link)).unwrap();
        }
        links
    }

    #[test]
    fn dispose_run_dir_relocates_a_kept_dir_with_every_symlink_shape() {
        let dir = TempDir::new().unwrap();
        let run = dir.path().join("tmp/svc/260928-014500-card-kH0HMRPD-1");
        let links = plant_run_dir(&run);
        let persist = dir.path().join("runs/svc");

        dispose_run_dir(&run, Some(&persist), false);

        let kept = persist.join("260928-014500-card-kH0HMRPD-1");
        for (link, target) in links {
            let path = kept.join(link);
            assert!(
                path.symlink_metadata().unwrap().file_type().is_symlink(),
                "{link} arrives as a symlink",
            );
            assert_eq!(std::fs::read_link(&path).unwrap(), Path::new(target));
        }
        assert_eq!(
            std::fs::read_to_string(kept.join("task.md")).unwrap(),
            "# 課題 🦀\n\nline two\n"
        );
        assert_eq!(
            std::fs::read_to_string(kept.join("sub/深い/file.txt")).unwrap(),
            "ネスト\n"
        );
        assert!(!run.exists(), "the source is gone once the copy landed");
        assert!(
            !dir.path().join("tmp/svc").exists(),
            "and so is its emptied parent",
        );
    }

    #[test]
    fn dispose_run_dir_deletes_a_clean_dir_and_only_an_empty_parent() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("tmp/svc");
        let run = root.join("260928-014500-card-a-1");
        let sibling = root.join("260928-014501-card-b-1");
        plant_run_dir(&run);
        std::fs::create_dir_all(&sibling).unwrap();
        let persist = dir.path().join("runs/svc");

        // A clean run is never copied, keep root or not.
        dispose_run_dir(&run, Some(&persist), true);
        assert!(!run.exists(), "a clean run dir is deleted");
        assert!(!persist.exists(), "and never copied");
        assert!(sibling.is_dir(), "a sibling keeps the parent alive");

        dispose_run_dir(&sibling, None, true);
        assert!(!root.exists(), "the last clean run takes the empty parent");
    }

    #[test]
    fn dispose_run_dir_keeps_an_unclean_dir_in_place_without_a_keep_root() {
        let dir = TempDir::new().unwrap();
        let run = dir.path().join("runs/svc/260928-014500-card-a-1");
        plant_run_dir(&run);

        dispose_run_dir(&run, None, false);
        assert_eq!(
            std::fs::read_to_string(run.join("task.md")).unwrap(),
            "# 課題 🦀\n\nline two\n",
            "a kept run already on the persistent tree stays where it is",
        );
    }

    #[test]
    fn dispose_run_dir_leaves_a_dir_with_no_last_component_alone() {
        // The clean arm is not driven here: `remove_dir_all("/")` is not a test. The same
        // `file_name()` guard is all that stands between the keep arm and a made-up name.
        let dir = TempDir::new().unwrap();
        let persist = dir.path().join("runs/svc");
        dispose_run_dir(Path::new("/"), Some(&persist), false);
        assert!(!persist.exists(), "no destination is invented for `/`");
    }

    #[test]
    fn a_fifo_in_a_kept_dir_is_skipped_not_blocked_on() {
        // `fs::copy` opens a FIFO for reading and blocks until a writer shows up — which
        // never happens. The move skips it and carries the rest.
        let dir = TempDir::new().unwrap();
        let run = dir.path().join("tmp/svc/260928-014500-card-a-1");
        plant_run_dir(&run);
        nix::unistd::mkfifo(&run.join("agent.pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let persist = dir.path().join("runs/svc");

        dispose_run_dir(&run, Some(&persist), false);

        let kept = persist.join("260928-014500-card-a-1");
        assert_eq!(
            std::fs::read_to_string(kept.join("task.md")).unwrap(),
            "# 課題 🦀\n\nline two\n"
        );
        assert!(
            kept.join("agent.pipe").symlink_metadata().is_err(),
            "the FIFO is not carried over",
        );
        assert!(!run.exists(), "and the move still completed");
    }

    #[test]
    fn free_bytes_reads_an_existing_dir_and_walks_up_from_a_missing_one() {
        let dir = TempDir::new().unwrap();
        assert!(free_bytes(dir.path()).unwrap() > 0);
        assert!(
            free_bytes(&dir.path().join("not/yet/made")).unwrap() > 0,
            "a path not created yet is measured at its nearest existing ancestor",
        );
    }
}
