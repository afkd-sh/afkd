//! The machine's membership of an organization on afkd's server: the credential file,
//! `<state dir>/cloud.json`, that `afkd cloud join` writes, `afkd cloud leave` removes, and the
//! daemon reads to know whether it runs its own files. It lives in the state directory and
//! never in a `.afkd` file, readable by its owner alone.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::{state_path, DefaultConfigPathError, CLOUD_FILENAME};

/// What the credential file holds: the server the machine joined, the organization and the
/// machine it is there, and the machine's credential, the bearer token every later request
/// carries.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Membership {
    /// The server's base URL, `https://app.afkd.sh` outside the tests.
    pub server: String,
    /// The organization's name, as its page's address spells it.
    pub organization: String,
    /// The machine's name, its hostname when it joined.
    pub machine: String,
    /// The machine's credential, `afk_machine_…`, which the server keeps only as a hash.
    pub credential: String,
}

// The credential is the machine's whole authority on the server.
impl fmt::Debug for Membership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Membership")
            .field("server", &self.server)
            .field("organization", &self.organization)
            .field("machine", &self.machine)
            .finish_non_exhaustive()
    }
}

/// Why the credential file could not be read. A file that is there and does not read is never
/// taken for no file: that would run the files of a machine meant to run an organization's
/// configurations.
#[derive(Debug, thiserror::Error)]
pub enum ReadMembershipError {
    /// The state directory that holds the file cannot be named.
    #[error(transparent)]
    NoStateDir(#[from] DefaultConfigPathError),
    /// The file is there and could not be read.
    #[error("cannot read afkd's credential file {}: {source}", path.display())]
    Unreadable {
        /// The file.
        path: PathBuf,
        /// Why it could not be read.
        source: io::Error,
    },
    /// The file was read and is not a credential file.
    #[error("afkd's credential file {} does not parse: {source}", path.display())]
    Malformed {
        /// The file.
        path: PathBuf,
        /// Where and why it does not parse.
        source: serde_json::Error,
    },
}

impl ReadMembershipError {
    /// The file that could not be read, `None` when no state directory could be named.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::NoStateDir(_) => None,
            Self::Unreadable { path, .. } | Self::Malformed { path, .. } => Some(path),
        }
    }
}

/// The credential file's path, `<state dir>/cloud.json`.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the state directory cannot be named.
pub fn file_path() -> Result<PathBuf, DefaultConfigPathError> {
    state_path(CLOUD_FILENAME)
}

/// The membership in the credential file, `None` when there is no file: the machine runs its
/// own files.
///
/// # Errors
///
/// Returns [`ReadMembershipError`] when the state directory cannot be named, or the file is
/// there and does not read as a membership.
pub fn read() -> Result<Option<Membership>, ReadMembershipError> {
    read_at(&file_path()?)
}

/// The membership in the credential file at `path`, `None` when there is none.
///
/// # Errors
///
/// Returns [`ReadMembershipError::Unreadable`] or [`ReadMembershipError::Malformed`] when the
/// file is there and does not read as a membership.
pub fn read_at(path: &Path) -> Result<Option<Membership>, ReadMembershipError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ReadMembershipError::Unreadable {
                path: path.to_owned(),
                source,
            })
        }
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|source| ReadMembershipError::Malformed {
            path: path.to_owned(),
            source,
        })
}

/// Writes `membership` to the credential file at `path`, readable and writable by its owner
/// alone, creating its directory. The file is written beside it and renamed over it, so a
/// reader sees the old file or the new one, never half of one.
///
/// # Errors
///
/// Returns the I/O error that stopped the directory, the file or the rename.
pub fn write_at(path: &Path, membership: &Membership) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let name = path.file_name().map_or_else(
        || CLOUD_FILENAME.into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let staged = path.with_file_name(format!(".{name}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)?;
    // The mode above applies only to a file the open creates, and a stale one may be left.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let mut text = serde_json::to_string_pretty(membership).map_err(io::Error::other)?;
    text.push('\n');
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&staged, path)
}

/// Removes the credential file at `path`: `true` when there was one.
///
/// # Errors
///
/// Returns the I/O error that stopped the removal of a file that is there.
pub fn remove_at(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A membership with a non-ASCII organization and machine, and a credential shaped as the
    /// server mints one.
    fn membership() -> Membership {
        Membership {
            server: "https://app.afkd.sh".to_owned(),
            organization: "acme".to_owned(),
            machine: "orbit-日本".to_owned(),
            credential: "afk_machine_Qm9vZ2xlIGlzIG5vdCBhIGNyZWRlbnRpYWwgYXQgYWxs".to_owned(),
        }
    }

    #[test]
    fn a_membership_round_trips_through_its_file_owned_by_its_owner_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = home.path().join("state").join(CLOUD_FILENAME);
        assert!(
            read_at(&path).unwrap().is_none(),
            "no file reads as no membership"
        );
        assert!(
            !remove_at(&path).unwrap(),
            "removing no file removes nothing"
        );

        write_at(&path, &membership()).unwrap();
        assert_eq!(read_at(&path).unwrap(), Some(membership()));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the credential file is its owner's alone");

        // A second write replaces the first and leaves no staged file behind.
        let moved = Membership {
            organization: "afkd-sh".to_owned(),
            ..membership()
        };
        write_at(&path, &moved).unwrap();
        assert_eq!(read_at(&path).unwrap(), Some(moved));
        let left: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [CLOUD_FILENAME], "only the credential file is left");

        assert!(remove_at(&path).unwrap(), "the file was there to remove");
        assert!(
            read_at(&path).unwrap().is_none(),
            "a removed file reads as none"
        );
    }

    #[test]
    fn a_file_that_does_not_read_is_an_error_naming_it_never_no_membership() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = home.path().join(CLOUD_FILENAME);
        for text in ["{", "", "[]", "{\"server\": \"https://app.afkd.sh\"}"] {
            fs::write(&path, text).unwrap();
            let err = read_at(&path).unwrap_err();
            assert!(
                matches!(err, ReadMembershipError::Malformed { .. }),
                "{text:?}: {err:?}"
            );
            assert_eq!(err.path(), Some(path.as_path()), "{text:?}");
            assert!(
                err.to_string().contains(&path.display().to_string()),
                "{text:?}: {err}"
            );
        }

        // A directory where the file should be is there and cannot be read.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let err = read_at(&path).unwrap_err();
        assert!(
            matches!(err, ReadMembershipError::Unreadable { .. }),
            "{err:?}"
        );
        assert!(
            err.to_string().starts_with(&format!(
                "cannot read afkd's credential file {}: ",
                path.display()
            )),
            "{err}"
        );
    }

    #[test]
    fn debug_leaves_the_credential_out() {
        let shown = format!("{:?}", membership());
        assert!(!shown.contains("afk_machine_"), "{shown}");
        assert!(
            shown.contains("orbit-日本") && shown.ends_with(".. }"),
            "{shown}"
        );
    }
}
