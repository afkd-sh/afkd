//! The real [`FileSystem`] adapter over `std::fs`.

use std::ffi::OsString;
use std::fs::{self, File, FileType, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use afkd_engine::filesystem::{DirEntry, EntryKind, FileLock, FileStat, FileSystem, TransferError};

/// A forked child that holds a copy of its parent's open fds until it is let go, for tests
/// here and downstream (the `testutil` feature) that put a lock under the fork-to-exec window
/// a parallel spawn opens.
#[cfg(any(test, feature = "testutil"))]
pub mod fork_hold;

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
        Ok(Box::new(File::open(path)?))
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

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok(DirEntry {
                    name: entry.file_name(),
                    kind: kind_of(entry.file_type()?),
                })
            })
            .collect()
    }

    fn stat(&self, path: &Path) -> io::Result<FileStat> {
        let meta = path.symlink_metadata()?;
        Ok(FileStat {
            size: meta.len(),
            modified: unix_seconds(meta.modified()?),
            changed: meta.ctime(),
            kind: kind_of(meta.file_type()),
        })
    }

    fn copy_path(&self, from: &Path, to: &Path) -> Result<(), TransferError> {
        let source = fs::metadata(from).map_err(TransferError::From)?;
        if source.is_dir() {
            refuse_onto_or_into(from, to)?;
            fs::create_dir(to).map_err(TransferError::To)?;
            return copy_entries(from, to);
        }
        if !source.is_file() {
            let odd = io::Error::other("not a file or a directory");
            return Err(TransferError::From(odd));
        }
        // Tell one file by its inode, so a hard link or a symlink to `from` is caught too.
        if let Ok(dest) = fs::metadata(to) {
            if (dest.dev(), dest.ino()) == (source.dev(), source.ino()) {
                return Err(TransferError::SameFile);
            }
        }
        copy_file(from, to)
    }

    fn move_path(&self, from: &Path, to: &Path) -> Result<(), TransferError> {
        let source = from.symlink_metadata().map_err(TransferError::From)?;
        if source.is_dir() {
            refuse_onto_or_into(from, to)?;
        } else if to.is_dir() && !is_link(to) {
            let dir = io::Error::from(io::ErrorKind::IsADirectory);
            return Err(TransferError::To(dir));
        }
        match fs::rename(from, to) {
            Err(err) if err.kind() == io::ErrorKind::CrossesDevices => move_across(from, to),
            renamed => renamed.map_err(TransferError::To),
        }
    }

    fn append(&self, path: &Path, text: &str) -> io::Result<()> {
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o666)
            .open(path)?
            .write_all(text.as_bytes())
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        if !is_link(link) {
            return std::os::unix::fs::symlink(target, link);
        }
        // Re-point a link in one rename, so a reader never finds it missing.
        let temp = temp_beside(link)?;
        std::os::unix::fs::symlink(target, &temp)?;
        let renamed = fs::rename(&temp, link);
        if renamed.is_err() {
            let _ = fs::remove_file(&temp);
        }
        renamed
    }

    fn try_lock(&self, path: &Path) -> io::Result<Option<FileLock>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o666)
            .open(path)?;
        // The lock is the open file's, so closing the file when the lock drops releases it.
        match file.try_lock() {
            Ok(()) => Ok(Some(FileLock::new(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }
}

/// What an entry of `file_type` is, as `lstat` read it.
fn kind_of(file_type: FileType) -> EntryKind {
    if file_type.is_symlink() {
        EntryKind::Link
    } else if file_type.is_dir() {
        EntryKind::Dir
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

/// `time` in whole seconds since the Unix epoch, rounded down, so a time before it is
/// negative.
fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_secs() as i64,
        Err(before) => {
            let before = before.duration();
            -(before.as_secs() as i64) - i64::from(before.subsec_nanos() > 0)
        }
    }
}

/// Whether `path` is a symbolic link itself.
fn is_link(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
}

/// A free temp name beside `path`, `.<name>.afkd-<pid>-<n>.tmp`, as [`write_atomic`] names
/// its own.
fn temp_beside(path: &Path) -> io::Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let mut temp_name = OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(
        ".afkd-{}-{}.tmp",
        process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(path.with_file_name(temp_name))
}

/// Refuses to put the directory `from` at `to` when anything is there already, or when
/// `to` is inside `from`.
fn refuse_onto_or_into(from: &Path, to: &Path) -> Result<(), TransferError> {
    if to.symlink_metadata().is_ok() {
        let exists = io::Error::from(io::ErrorKind::AlreadyExists);
        return Err(TransferError::To(exists));
    }
    let parent = match to.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let inside = match (fs::canonicalize(from), fs::canonicalize(parent)) {
        (Ok(from), Ok(parent)) => parent.starts_with(from),
        _ => false,
    };
    if inside {
        return Err(TransferError::IntoItself);
    }
    Ok(())
}

/// Copies the file at `from`, following a link, to `to` with its permission bits, replacing
/// a file there; a failure is tagged with the side it happened on.
fn copy_file(from: &Path, to: &Path) -> Result<(), TransferError> {
    let mut source = File::open(from).map_err(TransferError::From)?;
    let mode = source
        .metadata()
        .map_err(TransferError::From)?
        .permissions();
    let mut dest = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(to)
        .map_err(TransferError::To)?;
    io::copy(&mut source, &mut dest).map_err(TransferError::To)?;
    dest.set_permissions(mode).map_err(TransferError::To)
}

/// Copies the entries of the directory `src` into the existing directory `dst` without
/// following a link: a symlink is recreated with its target text, so a dangling or directory
/// link arrives as it was, and a directory is made afresh. FIFOs, sockets and devices are
/// skipped: a copy would block on a FIFO or fail on a socket. A failure is tagged with the
/// side it happened on.
fn copy_entries(src: &Path, dst: &Path) -> Result<(), TransferError> {
    for entry in fs::read_dir(src).map_err(TransferError::From)? {
        let entry = entry.map_err(TransferError::From)?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry.file_type().map_err(TransferError::From)?;
        if file_type.is_symlink() {
            let target = fs::read_link(&from).map_err(TransferError::From)?;
            std::os::unix::fs::symlink(target, &to).map_err(TransferError::To)?;
        } else if file_type.is_dir() {
            fs::create_dir(&to).map_err(TransferError::To)?;
            copy_entries(&from, &to)?;
        } else if file_type.is_file() {
            copy_file(&from, &to)?;
        }
    }
    Ok(())
}

/// Moves `from` to `to` on another device, where `rename` cannot: a copy, a link as the
/// link, then the source removed only once the copy landed. A file at `to` is replaced.
fn move_across(from: &Path, to: &Path) -> Result<(), TransferError> {
    let file_type = from
        .symlink_metadata()
        .map_err(TransferError::From)?
        .file_type();
    if file_type.is_dir() {
        fs::create_dir(to).map_err(TransferError::To)?;
        copy_entries(from, to)?;
        return fs::remove_dir_all(from).map_err(TransferError::From);
    }
    if file_type.is_symlink() {
        let target = fs::read_link(from).map_err(TransferError::From)?;
        let temp = temp_beside(to).map_err(TransferError::To)?;
        std::os::unix::fs::symlink(target, &temp).map_err(TransferError::To)?;
        if let Err(err) = fs::rename(&temp, to) {
            let _ = fs::remove_file(&temp);
            return Err(TransferError::To(err));
        }
    } else {
        copy_file(from, to)?;
    }
    fs::remove_file(from).map_err(TransferError::From)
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
/// fail with `EXDEV`. Links and special files are handled as [`copy_entries`] handles them.
fn copy_tree_preserving_links(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    copy_entries(src, dst).map_err(|err| match err {
        TransferError::From(err) | TransferError::To(err) => err,
        other => io::Error::other(other),
    })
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
    disk_use(path).map(|disk| disk.free)
}

/// How full a filesystem is: the bytes an unprivileged writer can still put on it, and its
/// size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUse {
    /// The bytes an unprivileged writer can still put on it.
    pub free: u64,
    /// Its size in bytes.
    pub total: u64,
}

/// How full the filesystem holding `path` is, measured at its nearest existing ancestor if it
/// does not exist yet.
///
/// # Errors
///
/// Returns the [`io::Error`] of a `statvfs(2)` that fails.
pub fn disk_use(path: &Path) -> io::Result<DiskUse> {
    let probe = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && matches!(p.try_exists(), Ok(true)))
        .unwrap_or(path);
    let st = nix::sys::statvfs::statvfs(probe).map_err(io::Error::from)?;
    let block = widen(st.fragment_size());
    Ok(DiskUse {
        free: widen(st.blocks_available()).saturating_mul(block),
        total: widen(st.blocks()).saturating_mul(block),
    })
}

/// Widens a C count to `u64`: `fsblkcnt_t` and `c_ulong` are `u32` or `u64` by target, and
/// `From` takes either without loss.
fn widen(n: impl Into<u64>) -> u64 {
    n.into()
}

#[cfg(test)]
mod tests {
    use super::fork_hold::ForkedHolder;
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    /// How long a test waits for a released lock to lock again. Generous, since the wait ends
    /// as soon as the lock is taken and only has to be finite: a loaded machine can be slow to
    /// run the forked child that holds it.
    const RELOCK_BOUND: Duration = Duration::from_secs(10);

    /// Tries to lock `path` every millisecond until it locks or `bound` passes. A lock this
    /// process dropped can stay held a moment longer: another test's spawn forks a child that
    /// holds a copy of the open file description until it execs.
    fn lock_within(path: &Path, bound: Duration) -> Option<FileLock> {
        let deadline = Instant::now() + bound;
        loop {
            let lock = RealFileSystem.try_lock(path).unwrap();
            if lock.is_some() || Instant::now() >= deadline {
                return lock;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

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
        // ADR-0033 §6: the two removal verbs reach `std::fs` as the language promises — a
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
        fs::create_dir_all(run.join("task")).unwrap();
        fs::write(run.join("task/README.md"), "# 課題 🦀\n\nline two\n").unwrap();
        fs::write(run.join("sub/深い/file.txt"), "ネスト\n").unwrap();
        let links = vec![
            ("link_dir", "sub"),
            ("link_file", "task/README.md"),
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
            fs::read_to_string(kept.join("task/README.md")).unwrap(),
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
            fs::read_to_string(run.join("task/README.md")).unwrap(),
            "# 課題 🦀\n\nline two\n",
        );
        // `/` has no last component: the `file_name()` guard is all that stands between
        // the keep arm and a made-up name. (The clean arm is not driven here:
        // `remove_dir_all("/")` is not a test.)
        let persist = dir.path().join("runs/svc-kept");
        dispose_run_dir(Path::new("/"), Some(&persist), false);
        assert!(!persist.exists(), "no destination is invented for `/`");
    }

    /// The kind of each entry `read_dir` lists, sorted by name.
    fn kinds(dir: &Path) -> Vec<(String, EntryKind)> {
        let mut kinds: Vec<_> = RealFileSystem
            .read_dir(dir)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.name.into_string().unwrap(), entry.kind))
            .collect();
        kinds.sort_by(|a, b| a.0.cmp(&b.0));
        kinds
    }

    #[test]
    fn read_dir_and_stat_read_each_entry_without_following_a_link() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let notes = dir.path().join("rapport — 日本.md");
        fs::write(&notes, NOTES).unwrap();
        fs::create_dir(dir.path().join("深い dir")).unwrap();
        std::os::unix::fs::symlink("深い dir", dir.path().join("to dir")).unwrap();
        std::os::unix::fs::symlink("gone ✓", dir.path().join("dangling")).unwrap();
        nix::unistd::mkfifo(&dir.path().join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert_eq!(
            kinds(dir.path()),
            [
                ("dangling".to_owned(), EntryKind::Link),
                ("pipe".to_owned(), EntryKind::Other),
                ("rapport — 日本.md".to_owned(), EntryKind::File),
                ("to dir".to_owned(), EntryKind::Link),
                ("深い dir".to_owned(), EntryKind::Dir),
            ]
        );
        assert_eq!(
            kinds(&dir.path().join("to dir")),
            [],
            "a link to a dir is listed through"
        );
        let not_dir = fs.read_dir(&notes).unwrap_err();
        assert_eq!(not_dir.kind(), io::ErrorKind::NotADirectory);

        let stamp = UNIX_EPOCH + Duration::from_millis(1_760_015_760_900);
        File::options()
            .write(true)
            .open(&notes)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let stat = fs.stat(&notes).unwrap();
        let now = unix_seconds(SystemTime::now());
        assert!(
            (stat.changed - now).abs() <= 60,
            "the ctime is when the entry changed, not its moved-back mtime: {} vs {now}",
            stat.changed
        );
        assert_eq!(
            stat,
            FileStat {
                size: NOTES.len() as u64,
                modified: 1_760_015_760,
                changed: stat.changed,
                kind: EntryKind::File
            },
            "the size in bytes, the time rounded down"
        );
        let link = fs.stat(&dir.path().join("to dir")).unwrap();
        assert_eq!(
            (link.kind, link.size),
            (EntryKind::Link, "深い dir".len() as u64)
        );
        // A link reports its own ctime: bump the target's and the two part.
        thread::sleep(Duration::from_millis(1_100));
        {
            use std::os::unix::fs::PermissionsExt;
            let target = dir.path().join("深い dir");
            fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let link_path = dir.path().join("to dir");
        let link = fs.stat(&link_path).unwrap();
        assert_eq!(link.changed, link_path.symlink_metadata().unwrap().ctime());
        assert!(
            link.changed < fs::metadata(&link_path).unwrap().ctime(),
            "the link's own ctime, not its target's"
        );
        assert_eq!(
            fs.stat(&dir.path().join("dangling")).unwrap().kind,
            EntryKind::Link
        );
        assert_eq!(
            fs.stat(&dir.path().join("深い dir")).unwrap().kind,
            EntryKind::Dir
        );
        let gone = fs.stat(&dir.path().join("gone ✓")).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_time_before_the_epoch_rounds_down_to_negative_seconds() {
        let secs = Duration::from_secs;
        assert_eq!(unix_seconds(UNIX_EPOCH + secs(7)), 7);
        assert_eq!(unix_seconds(UNIX_EPOCH - secs(7)), -7);
        let a_bit = Duration::from_millis(1_500);
        assert_eq!(unix_seconds(UNIX_EPOCH - a_bit), -2);
    }

    #[test]
    fn copy_path_copies_a_file_with_its_mode_and_a_tree_with_its_links() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let script = dir.path().join("build — 日本.sh");
        fs::write(&script, NOTES).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).unwrap();
        let copy = dir.path().join("copie ✓.sh");
        fs::write(&copy, "an older, longer copy that is replaced whole\n").unwrap();
        fs.copy_path(&script, &copy).unwrap();
        assert_eq!(fs::read_to_string(&copy).unwrap(), NOTES);
        let mode = fs::metadata(&copy).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750);

        // A link given as the source is followed.
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink("build — 日本.sh", &alias).unwrap();
        let through = dir.path().join("through");
        fs.copy_path(&alias, &through).unwrap();
        assert!(through.symlink_metadata().unwrap().is_file());

        let run = dir.path().join("run");
        let links = plant_run_dir(&run);
        nix::unistd::mkfifo(&run.join("agent.pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let kept = dir.path().join("kept 日本");
        fs.copy_path(&run, &kept).unwrap();
        for (link, target) in links {
            assert_eq!(
                fs::read_link(kept.join(link)).unwrap(),
                Path::new(target),
                "{link}"
            );
        }
        assert_eq!(
            fs::read_to_string(kept.join("sub/深い/file.txt")).unwrap(),
            "ネスト\n"
        );
        assert!(
            kept.join("agent.pipe").symlink_metadata().is_err(),
            "the fifo is skipped"
        );
        assert!(run.join("task/README.md").is_file(), "the source stays");
    }

    #[test]
    fn copy_path_refuses_each_copy_it_cannot_make_by_its_side() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let tree = dir.path().join("web");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("index.html"), "<p>日本</p>").unwrap();
        let notes = dir.path().join("notes ünï.md");
        fs::write(&notes, NOTES).unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let side = |result: Result<(), TransferError>| match result.unwrap_err() {
            TransferError::From(err) => format!("from {:?}", err.kind()),
            TransferError::To(err) => format!("to {:?}", err.kind()),
            TransferError::IntoItself => "into itself".to_owned(),
            TransferError::SameFile => "same file".to_owned(),
        };
        assert_eq!(
            side(fs.copy_path(&dir.path().join("gone"), &empty)),
            "from NotFound"
        );
        assert_eq!(side(fs.copy_path(&tree, &empty)), "to AlreadyExists");
        assert_eq!(side(fs.copy_path(&tree, &notes)), "to AlreadyExists");
        assert_eq!(side(fs.copy_path(&notes, &empty)), "to IsADirectory");
        assert_eq!(
            side(fs.copy_path(&tree, &tree.join("inner"))),
            "into itself"
        );
        assert_eq!(side(fs.copy_path(&notes, &notes)), "same file");
        let alias = dir.path().join("alias.md");
        std::os::unix::fs::symlink("notes ünï.md", &alias).unwrap();
        assert_eq!(side(fs.copy_path(&notes, &alias)), "same file");
        let hard = dir.path().join("hard.md");
        fs::hard_link(&notes, &hard).unwrap();
        assert_eq!(side(fs.copy_path(&notes, &hard)), "same file");
        assert_eq!(side(fs.copy_path(&alias, &hard)), "same file");
        assert_eq!(
            fs::read_to_string(&notes).unwrap(),
            NOTES,
            "never truncated"
        );
        let orphan = dir.path().join("gone/x.md");
        assert_eq!(side(fs.copy_path(&notes, &orphan)), "to NotFound");
        assert_eq!(side(fs.copy_path(&tree, &orphan)), "to NotFound");
        assert_eq!(
            listing(&empty),
            Vec::<String>::new(),
            "nothing was copied into a refusal"
        );
        assert_eq!(listing(&tree), ["index.html"]);
    }

    #[test]
    fn move_path_renames_replacing_a_file_but_never_a_directory() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let notes = dir.path().join("notes ünï.md");
        fs::write(&notes, NOTES).unwrap();
        let moved = dir.path().join("déplacé ✓.md");
        fs::write(&moved, "old").unwrap();
        fs.move_path(&notes, &moved).unwrap();
        assert!(!notes.exists());
        assert_eq!(fs::read_to_string(&moved).unwrap(), NOTES);
        // A move onto a hard link of the source changes nothing, as `rename` does.
        let hard = dir.path().join("hard.md");
        fs::hard_link(&moved, &hard).unwrap();
        fs.move_path(&moved, &hard).unwrap();
        assert_eq!(fs::read_to_string(&moved).unwrap(), NOTES);
        assert_eq!(fs::read_to_string(&hard).unwrap(), NOTES);

        let tree = dir.path().join("web");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("index.html"), "x").unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert!(matches!(
            fs.move_path(&tree, &empty),
            Err(TransferError::To(err)) if err.kind() == io::ErrorKind::AlreadyExists
        ));
        assert!(matches!(
            fs.move_path(&moved, &empty),
            Err(TransferError::To(err)) if err.kind() == io::ErrorKind::IsADirectory
        ));
        assert!(matches!(
            fs.move_path(&tree, &tree.join("inner")),
            Err(TransferError::IntoItself)
        ));
        assert!(matches!(
            fs.move_path(&dir.path().join("gone"), &empty.join("x")),
            Err(TransferError::From(err)) if err.kind() == io::ErrorKind::NotFound
        ));
        let site = dir.path().join("site 日本");
        fs.move_path(&tree, &site).unwrap();
        assert!(site.join("index.html").is_file() && !tree.exists());

        // A link moves as the link, its target text kept.
        let link = dir.path().join("current");
        std::os::unix::fs::symlink("site 日本", &link).unwrap();
        let renamed = empty.join("lien");
        fs.move_path(&link, &renamed).unwrap();
        assert_eq!(fs::read_link(&renamed).unwrap(), Path::new("site 日本"));
    }

    #[test]
    fn a_move_across_devices_copies_then_removes_the_source() {
        let dir = TempDir::new().unwrap();
        let run = dir.path().join("run");
        let links = plant_run_dir(&run);
        let kept = dir.path().join("kept");
        move_across(&run, &kept).unwrap();
        assert!(!run.exists(), "the source is gone once the copy landed");
        for (link, target) in links {
            assert_eq!(
                fs::read_link(kept.join(link)).unwrap(),
                Path::new(target),
                "{link}"
            );
        }
        let task = kept.join("task/README.md");
        let file = dir.path().join("task — moved.md");
        fs::write(&file, "old").unwrap();
        move_across(&task, &file).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "# 課題 🦀\n\nline two\n"
        );
        assert!(!task.exists());
        let link = dir.path().join("link_dir");
        move_across(&kept.join("link_dir"), &link).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("sub"));
        assert!(kept.join("link_dir").symlink_metadata().is_err());
    }

    #[test]
    fn append_creates_a_file_then_adds_to_its_end_but_never_makes_a_parent() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let log = dir.path().join("journal — 日本.log");
        fs.append(&log, "一\n").unwrap();
        fs.append(&log, NOTES).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), format!("一\n{NOTES}"));
        let orphan = fs.append(&dir.path().join("gone/x.log"), "x").unwrap_err();
        assert_eq!(orphan.kind(), io::ErrorKind::NotFound);
        assert!(!dir.path().join("gone").exists());
        let into_dir = fs.append(dir.path(), "x").unwrap_err();
        assert_eq!(into_dir.kind(), io::ErrorKind::IsADirectory);
    }

    #[test]
    fn symlink_writes_its_target_as_given_and_re_points_only_a_link() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let link = dir.path().join("current ✓");
        fs.symlink(Path::new("releases/v1 — 日本"), &link).unwrap();
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("releases/v1 — 日本")
        );
        fs.symlink(Path::new("releases/v2"), &link).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("releases/v2"));
        assert_eq!(listing(dir.path()), ["current ✓"], "no temp link is left");

        let notes = dir.path().join("notes.md");
        fs::write(&notes, NOTES).unwrap();
        let taken = fs.symlink(Path::new("releases/v2"), &notes).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&notes).unwrap(), NOTES);
        let orphan = fs
            .symlink(Path::new("x"), &dir.path().join("gone/link"))
            .unwrap_err();
        assert_eq!(orphan.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn try_lock_holds_a_file_until_the_lock_drops_and_never_truncates_it() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let path = dir.path().join("ビルド.lock");
        let first = fs.try_lock(&path).unwrap();
        assert!(first.is_some(), "a free file locks");
        assert!(fs.try_lock(&path).unwrap().is_none(), "a held one does not");
        drop(first);
        fs::write(&path, "pid 42\n").unwrap();
        let again = lock_within(&path, RELOCK_BOUND);
        assert!(
            again.is_some(),
            "a released one locks again within {RELOCK_BOUND:?}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "pid 42\n");
        let orphan = fs.try_lock(&dir.path().join("gone/x.lock")).unwrap_err();
        assert_eq!(orphan.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_forked_childs_copy_holds_a_dropped_lock_until_it_lets_go() {
        let dir = TempDir::new().unwrap();
        let fs = RealFileSystem;
        let path = dir.path().join("ビルド — 長い名前のロック.lock");
        let first = fs.try_lock(&path).unwrap();
        assert!(first.is_some(), "a free file locks");
        let mut holder = ForkedHolder::fork().unwrap();
        drop(first);
        assert!(
            fs.try_lock(&path).unwrap().is_none(),
            "the child's copy keeps the dropped lock held"
        );
        holder.let_go();
        assert!(
            lock_within(&path, RELOCK_BOUND).is_some(),
            "the relock is reached within {RELOCK_BOUND:?} once the child lets go"
        );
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

    #[test]
    fn disk_use_reads_the_free_bytes_within_the_size() {
        let dir = TempDir::new().unwrap();
        let disk = disk_use(dir.path()).unwrap();
        assert!(
            0 < disk.free && disk.free <= disk.total,
            "{disk:?} of {}",
            dir.path().display()
        );
        assert_eq!(
            disk_use(&dir.path().join("not/yet/made")).unwrap().total,
            disk.total,
            "a missing path is measured at the dir above it"
        );
    }
}
