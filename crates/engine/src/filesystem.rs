//! The filesystem seam: the file operations the interpreter needs, satisfied in the
//! adapter crate.

use std::any::Any;
use std::ffi::OsString;
use std::path::Path;
use std::{fmt, io};

/// Filesystem operations the interpreter and context resolution need.
pub trait FileSystem {
    /// Whether `path` names an existing entry.
    fn exists(&self, path: &Path) -> bool;
    /// Whether `path` names an existing directory.
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether `path` names an existing regular file, following symlinks.
    fn is_file(&self, path: &Path) -> bool;
    /// Deletes the file at `path`.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the delete fails with.
    fn delete(&self, path: &Path) -> io::Result<()>;
    /// Removes the empty directory at `path`; a non-empty one is an error.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the removal fails with.
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    /// Removes the directory at `path` and all its contents.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of the first entry that cannot be removed.
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Reads `path` to a `String`.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the read fails with.
    fn read(&self, path: &Path) -> io::Result<String>;
    /// Opens `path` to read its bytes in pieces, following symlinks; a directory may open
    /// and fail on its first read.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the open fails with.
    fn open(&self, path: &Path) -> io::Result<Box<dyn io::Read>>;
    /// Replaces `path`'s content with `text` through a temporary file renamed over it, so a
    /// reader never sees half of it and a failed write leaves the old content. A missing
    /// parent is an error.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the write or the rename fails with.
    fn write(&self, path: &Path, text: &str) -> io::Result<()>;
    /// Creates the directory at `path`; a missing parent or an existing `path` is an error.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the creation fails with.
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Creates `path` and all missing parents.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of the first directory that cannot be created.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// Copies a resolved skill directory `src` to `dst`, preserving modes and leaving an
    /// existing leaf untouched.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of the first entry that cannot be copied.
    fn link_skill(&self, src: &Path, dst: &Path) -> io::Result<()>;
    /// The entries of the directory at `path`, following a link to it, each without `.` and
    /// `..` and described without following it, in no set order.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the directory cannot be read with.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>>;
    /// What the entry at `path` is, read without following a link.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the entry cannot be read with.
    fn stat(&self, path: &Path) -> io::Result<FileStat>;
    /// Copies the file at `from`, following a link, to `to` with its permission bits,
    /// replacing a file there; or the directory at `from` whole to `to`, which must not exist,
    /// its links copied as links and its fifos, sockets and devices skipped.
    ///
    /// # Errors
    ///
    /// Returns the [`TransferError`] of the side that failed, or of a copy into itself or onto
    /// itself.
    fn copy_path(&self, from: &Path, to: &Path) -> Result<(), TransferError>;
    /// Moves the entry at `from`, a link as the link, to `to`, replacing a file there but
    /// never a directory; across devices it is copied, then removed once the copy landed.
    ///
    /// # Errors
    ///
    /// Returns the [`TransferError`] of the side that failed, or of a move into itself.
    fn move_path(&self, from: &Path, to: &Path) -> Result<(), TransferError>;
    /// Adds `text` at the end of the file at `path`, creating a missing file but never its
    /// parent.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the open or the write fails with.
    fn append(&self, path: &Path, text: &str) -> io::Result<()>;
    /// Makes `link` a symbolic link whose target is `target` as written, replacing a link
    /// already at `link` in one rename; any other entry there is
    /// [`io::ErrorKind::AlreadyExists`].
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the link cannot be made with.
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()>;
    /// Takes an exclusive lock on the file at `path`, created when missing and never
    /// truncated: the lock, held until it drops, or `None` when someone else holds it.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the file cannot be opened or locked with.
    fn try_lock(&self, path: &Path) -> io::Result<Option<FileLock>>;
}

/// What an entry is, read without following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link, whatever it points at.
    Link,
    /// A fifo, a socket or a device.
    Other,
}

/// One entry of a directory, as [`FileSystem::read_dir`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Its name, which need not be UTF-8.
    pub name: OsString,
    /// What it is.
    pub kind: EntryKind,
}

/// What [`FileSystem::stat`] read of one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    /// Its size in bytes.
    pub size: u64,
    /// When it was last modified, in whole seconds since the Unix epoch, rounded down.
    pub modified: i64,
    /// When the entry itself last changed (its ctime), in whole seconds since the Unix epoch,
    /// rounded down.
    pub changed: i64,
    /// What it is.
    pub kind: EntryKind,
}

/// Why [`FileSystem::copy_path`] or [`FileSystem::move_path`] failed.
#[derive(Debug)]
pub enum TransferError {
    /// The source could not be read or removed.
    From(io::Error),
    /// The destination could not be written.
    To(io::Error),
    /// The destination is inside the source directory.
    IntoItself,
    /// The source and the destination are one file.
    SameFile,
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::From(err) => write!(f, "source: {err}"),
            Self::To(err) => write!(f, "destination: {err}"),
            Self::IntoItself => f.write_str("the destination is inside the source directory"),
            Self::SameFile => f.write_str("the source and the destination are one file"),
        }
    }
}

impl std::error::Error for TransferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::From(err) | Self::To(err) => Some(err),
            Self::IntoItself | Self::SameFile => None,
        }
    }
}

/// An exclusive lock [`FileSystem::try_lock`] took, released when it drops.
pub struct FileLock {
    /// The adapter's own handle, whose drop releases the lock.
    _guard: Box<dyn Any + Send>,
}

impl FileLock {
    /// A lock held for as long as `guard`, the adapter's own handle, lives.
    #[must_use]
    pub fn new(guard: impl Any + Send) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

impl fmt::Debug for FileLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileLock").finish_non_exhaustive()
    }
}
