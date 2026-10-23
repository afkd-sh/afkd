//! The filesystem seam: the file operations the interpreter needs, satisfied in the
//! adapter crate.

use std::io;
use std::path::Path;

/// Filesystem operations the interpreter and context resolution need.
pub trait FileSystem {
    /// Whether `path` names an existing entry.
    fn exists(&self, path: &Path) -> bool;
    /// Whether `path` names an existing directory.
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether `path` names an existing regular file, following symlinks.
    fn is_file(&self, path: &Path) -> bool;
    /// Delete the file at `path`.
    fn delete(&self, path: &Path) -> io::Result<()>;
    /// Remove the empty directory at `path`; a non-empty one is an error.
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    /// Remove the directory at `path` and all its contents.
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Read `path` to a `String`.
    fn read(&self, path: &Path) -> io::Result<String>;
    /// Replace `path`'s content with `text` through a temporary file renamed over it, so a
    /// reader never sees half of it and a failed write leaves the old content. A missing
    /// parent is an error.
    fn write(&self, path: &Path, text: &str) -> io::Result<()>;
    /// Create the directory at `path`; a missing parent or an existing `path` is an error.
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Create `path` and all missing parents.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Copy a resolved skill directory `src` to `dst`, preserving modes and leaving an
    /// existing leaf untouched.
    fn link_skill(&self, src: &Path, dst: &Path) -> io::Result<()>;
}
