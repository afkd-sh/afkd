//! The filesystem seam: the file operations the interpreter and context
//! resolution need.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: real filesystem work lives in the effectful adapter crate. Keeping
//! the definition here (and the implementation there) makes the dependency arrow
//! physically prevent effectful code from leaking into the interpreter.

use std::io;
use std::path::Path;

/// Filesystem operations the interpreter and context resolution need.
pub trait FileSystem {
    /// Whether `path` names an existing entry.
    fn exists(&self, path: &Path) -> bool;
    /// Whether `path` names an existing **directory** (ADR-0033 §6).
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether `path` names an existing **regular file** (follows symlinks).
    fn is_file(&self, path: &Path) -> bool;
    /// Delete the file at `path`.
    fn delete(&self, path: &Path) -> io::Result<()>;
    /// Remove the **empty** directory at `path` (strict `rmdir`): a non-empty
    /// directory surfaces as an error (ADR-0033 §6).
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    /// Remove the directory at `path` and all its contents (`rm -rf`-style,
    /// ADR-0033 §6).
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Read `path` to a `String`.
    fn read(&self, path: &Path) -> io::Result<String>;
    /// Replace `path`'s whole content with `text`, creating the file if need be: through a
    /// temporary file beside it renamed over it, so a reader never sees half of it and a
    /// failed write leaves the old content. A missing parent is an error, never created.
    fn write(&self, path: &Path, text: &str) -> io::Result<()>;
    /// Create the directory at `path` (strict `mkdir`): a missing parent or an
    /// already-existing `path` surfaces as an error (ADR-0033 §6).
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Create `path` and all missing parents.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Copy a resolved skill directory `src` into `dst` so the worker discovers
    /// it (leaving an existing leaf untouched, preserving file modes).
    fn link_skill(&self, src: &Path, dst: &Path) -> io::Result<()>;
}
