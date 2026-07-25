//! The real [`FileSystem`] adapter over `std::fs`.

use std::fs;
use std::io;
use std::path::Path;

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

/// Recursively copy the directory tree `src` into `dst`, creating `dst` and its
/// contents. Files go through [`fs::copy`], which **copies the source's
/// permission bits**, so a skill's executable helpers (e.g. a `*.py`/`*.sh`)
/// keep their exec bit without a manual `set_permissions`. Non-directory,
/// non-regular entries (an internal symlink, rare in a skill) fall to `fs::copy`
/// too, which follows and copies content.
///
/// Two callers: skill staging above, and the `persist_runs false` fault relocation in
/// [`crate::service::ServiceRunner`], which moves a faulted run dir off the ephemeral
/// temp base onto the persistent runs tree — a **cross-device** move, so a `rename`
/// would fail with `EXDEV` and this recursive copy is the move.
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
}
