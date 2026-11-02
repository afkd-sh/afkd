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

    fn open(&self, path: &Path) -> io::Result<Box<dyn io::Read>> {
        Ok(Box::new(fs::File::open(path)?))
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
        // Never overwrite an existing leaf: a project's own copy of a skill wins.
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

/// Replaces `path`'s content with `bytes` through a synced temp file beside it renamed
/// over it, so a reader sees the old content or the new, never half; a failure removes
/// the temp and leaves `path` as it was. A resolving symlink is written through, an
/// existing file keeps its permission bits, and a missing parent is never created.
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
    let mut write_temp = || {
        if let Ok(meta) = fs::metadata(&target) {
            if meta.is_file() {
                file.set_permissions(meta.permissions())?;
            }
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, &target)
    };
    let written = write_temp();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Recursively copy `src` into `dst`, following symlinks: skill staging, where a staged
/// skill must be a real copy pointing at nothing outside the scratch. [`fs::copy`] keeps
/// permission bits, so executable helpers stay executable.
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

/// Recursively copy `src` into `dst` without following a link, the run-dir move behind
/// [`dispose_run_dir`]: temp and the runs tree are different devices, so a `rename` would
/// fail with `EXDEV`. A symlink is recreated with its target text, so a dangling or
/// directory link arrives as it was. FIFOs, sockets and devices are skipped: `fs::copy`
/// would block on a FIFO or fail on a socket, aborting the move.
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

/// Disposes of a `persist_runs false` run dir at the end of its run, for the keyless
/// runner and a plugin trigger's attempts alike. Best-effort: errors are swallowed.
///
/// A clean run's dir is deleted, then its per-service root with a strict `rmdir`, which
/// refuses a non-empty directory: that refusal is the guard against deleting a kept
/// sibling or a concurrent run's dir, with no lock. A failed run is kept; from an
/// ephemeral base it is moved to `keep_under`, its source deleted only once the copy
/// succeeded. The caller closes the transcripts first.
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

/// The bytes an unprivileged writer can still put on the filesystem holding `path`,
/// measured at its nearest existing ancestor if it does not exist yet.
///
/// # Errors
///
/// Returns the [`io::Error`] of a `statvfs(2)` that fails.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let probe = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && matches!(p.try_exists(), Ok(true)))
        .unwrap_or(path);
    let st = nix::sys::statvfs::statvfs(probe).map_err(io::Error::from)?;
    let free = widen(st.blocks_available()).saturating_mul(widen(st.fragment_size()));
    Ok(free)
}

/// Widens a C count to `u64`: `fsblkcnt_t` and `c_ulong` are `u32` or `u64` by target, and
/// `From` takes either without loss.
fn widen(n: impl Into<u64>) -> u64 {
    n.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// What a write leaves: multi-line, wide, quoted, with a `$` and a backtick.
    const NOTES: &str = "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n";

    /// The names in `dir`, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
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
        let fs = RealFileSystem;
        let notes = dir.path().join("notes ünï.md");

        fs.write(&notes, NOTES).unwrap();
        assert_eq!(fs::read_to_string(&notes).unwrap(), NOTES);
        fs.write(&notes, "short").unwrap();
        assert_eq!(fs::read_to_string(&notes).unwrap(), "short");
        assert_eq!(
            listing(dir.path()),
            ["notes ünï.md"],
            "no temp file is left"
        );

        // An existing file keeps its mode; a new one gets the mode `fs::write` gives.
        fs::set_permissions(&notes, fs::Permissions::from_mode(0o640)).unwrap();
        fs.write(&notes, NOTES).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&notes), 0o640);
        let sibling = dir.path().join("sibling");
        fs::write(&sibling, "x").unwrap();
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
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("kept"), "x").unwrap();
        let err = fs.write(&sub, NOTES).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);
        assert_eq!(listing(&sub), ["kept"], "the directory is untouched");

        // Through a link, the file it points at gets the text and the link stays one.
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink("notes ünï.md", &link).unwrap();
        fs.write(&link, "through the link\n").unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&notes).unwrap(), "through the link\n");
        assert_eq!(
            listing(dir.path()),
            ["fresh", "link.md", "notes ünï.md", "sibling", "sub"]
        );
    }

    #[test]
    fn open_reads_a_files_bytes_whatever_they_are() {
        use io::Read as _;

        // Bytes that are not UTF-8 come back as they are; a missing path fails to open,
        // and a directory opens but fails on its first read.
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let mut bytes = vec![0xff, 0xfe, 0x00, b'\n', 0x80];
        bytes.extend_from_slice("日本 ✓".as_bytes());
        let blob = dir.path().join("site — 日本.tar");
        fs::write(&blob, &bytes).unwrap();
        let mut read = Vec::new();
        fs.open(&blob).unwrap().read_to_end(&mut read).unwrap();
        assert_eq!(read, bytes);

        let gone = fs.open(&dir.path().join("gone ✓.bin")).err().unwrap();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);

        let mut opened = fs.open(dir.path()).unwrap();
        let err = opened.read(&mut [0; 16]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);
    }

    #[test]
    fn remove_dir_is_strict_and_remove_dir_all_is_recursive() {
        // ADR-0033 §6: the two removal verbs reach `std::fs` as the DSL promises — a
        // strict `rmdir` refuses a non-empty directory, so a slip swapping the two would
        // delete a tree the author only asked to remove if empty.
        let dir = TempDir::new().unwrap();
        let tree = dir.path().join("ビルド — out");
        fs::create_dir_all(tree.join("deep")).unwrap();
        fs::write(tree.join("deep/kept.txt"), "x").unwrap();
        assert!(
            RealFileSystem.remove_dir(&tree).is_err(),
            "a non-empty rmdir errors"
        );
        assert!(tree.join("deep/kept.txt").is_file(), "and removes nothing");
        RealFileSystem.remove_dir_all(&tree).unwrap();
        assert!(!tree.exists());
    }

    #[test]
    fn a_failed_write_leaves_the_old_content_and_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let notes = locked.join("notes.md");
        fs::write(&notes, NOTES).unwrap();
        let set_mode =
            |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o555);
        // Root writes into a read-only directory anyway, so there is no failure to see.
        let probe = locked.join("probe");
        if fs::write(&probe, "").is_ok() {
            fs::remove_file(&probe).unwrap();
            set_mode(0o755);
            return;
        }

        let written = RealFileSystem.write(&notes, "new\n");
        set_mode(0o755);
        assert_eq!(written.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&notes).unwrap(), NOTES);
        assert_eq!(listing(&locked), ["notes.md"]);
    }

    #[test]
    fn link_skill_copies_the_tree_preserving_exec_and_never_overwrites() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let src = dir.path().join("skill-src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "do a thing").unwrap();
        // An executable helper (skills ship these, e.g. a skill's `*.py`); the exec
        // bit must survive the copy or the helper silently stops running.
        let helper = src.join("helper.py");
        fs::write(&helper, "#!/usr/bin/env python3\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        // An internal link is copied *through* (ADR-0062 amendment), unlike the run-dir
        // move's link-preserving copy: a staged skill points at nothing outside scratch.
        std::os::unix::fs::symlink("helper.py", src.join("alias.py")).unwrap();

        let dst = dir.path().join(".skills/my-skill");
        fs.link_skill(&src, &dst).unwrap();
        assert!(dst.exists());
        assert_eq!(
            fs::read_to_string(dst.join("SKILL.md")).unwrap(),
            "do a thing"
        );
        // The helper's content and exec bit both came across.
        let staged_helper = dst.join("helper.py");
        assert_eq!(
            fs::read_to_string(&staged_helper).unwrap(),
            "#!/usr/bin/env python3\n"
        );
        let mode = fs::metadata(&staged_helper).unwrap().permissions().mode();
        assert_ne!(
            mode & 0o111,
            0,
            "exec bit must survive the copy, got {mode:o}"
        );
        let alias = dst.join("alias.py");
        let meta = alias.symlink_metadata().unwrap();
        assert!(
            meta.file_type().is_file(),
            "the staged alias is a real file"
        );
        assert_eq!(
            fs::read_to_string(&alias).unwrap(),
            "#!/usr/bin/env python3\n"
        );
        assert_ne!(meta.permissions().mode() & 0o111, 0, "with the exec bit");
        // A real copy, not a symlink (the staging dir points at nothing outside
        // the run dir).
        assert!(
            !dst.symlink_metadata().unwrap().file_type().is_symlink(),
            "staged skill must be a real directory, not a symlink"
        );

        // A second link to a different src must not overwrite the existing leaf.
        let other = dir.path().join("other-src");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("SKILL.md"), "different").unwrap();
        fs.link_skill(&other, &dst).unwrap();
        assert_eq!(
            fs::read_to_string(dst.join("SKILL.md")).unwrap(),
            "do a thing",
            "existing skill leaf must be left untouched"
        );
    }

    /// A kept run dir as an agent leaves it: a multi-line CJK brief, a nested dir with a
    /// wide name, and every link shape — relative to a dir, to a file, dangling, absolute.
    fn plant_run_dir(run: &Path) -> Vec<(&'static str, &'static str)> {
        fs::create_dir_all(run.join("sub/深い")).unwrap();
        fs::write(run.join("task.md"), "# 課題 🦀\n\nline two\n").unwrap();
        fs::write(run.join("sub/深い/file.txt"), "ネスト\n").unwrap();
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
        // `fs::copy` opens a FIFO for reading and blocks until a writer shows up — which
        // never happens. The move skips it and carries the rest.
        nix::unistd::mkfifo(&run.join("agent.pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let persist = dir.path().join("runs/svc");

        dispose_run_dir(&run, Some(&persist), false);

        let kept = persist.join("260928-014500-card-kH0HMRPD-1");
        for (link, target) in links {
            let path = kept.join(link);
            assert!(
                path.symlink_metadata().unwrap().file_type().is_symlink(),
                "{link} arrives as a symlink",
            );
            assert_eq!(fs::read_link(&path).unwrap(), Path::new(target));
        }
        assert_eq!(
            fs::read_to_string(kept.join("task.md")).unwrap(),
            "# 課題 🦀\n\nline two\n"
        );
        assert_eq!(
            fs::read_to_string(kept.join("sub/深い/file.txt")).unwrap(),
            "ネスト\n"
        );
        assert!(
            kept.join("agent.pipe").symlink_metadata().is_err(),
            "the FIFO is not carried over",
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
        fs::create_dir_all(&sibling).unwrap();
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
    fn dispose_run_dir_without_a_destination_leaves_the_dir_alone() {
        let dir = TempDir::new().unwrap();
        let run = dir.path().join("runs/svc/260928-014500-card-a-1");
        plant_run_dir(&run);

        // A kept run already on the persistent tree stays where it is.
        dispose_run_dir(&run, None, false);
        assert_eq!(
            fs::read_to_string(run.join("task.md")).unwrap(),
            "# 課題 🦀\n\nline two\n",
        );
        // `/` has no last component: the `file_name()` guard is all that stands between
        // the keep arm and a made-up name. (The clean arm is not driven here:
        // `remove_dir_all("/")` is not a test.)
        let persist = dir.path().join("runs/svc-kept");
        dispose_run_dir(Path::new("/"), Some(&persist), false);
        assert!(!persist.exists(), "no destination is invented for `/`");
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
