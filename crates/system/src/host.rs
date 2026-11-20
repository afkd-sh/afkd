//! The real [`Host`] adapter: the machine's name from `gethostname(2)` and a program's path
//! off a `PATH`, which `std:os` reads (reference §14.12), and the daemon's home directory,
//! which `std:path` reads (reference §14.18).

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use afkd_engine::host::Host;

use crate::readiness::is_executable_file;

/// The daemon user's home directory from the passwd database, where a child that has no
/// `HOME` finds its own; `None` when the lookup fails or finds no entry.
#[must_use]
pub fn passwd_home() -> Option<PathBuf> {
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.dir)
}

/// The [`Host`] afkd runs on.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHost;

impl Host for SystemHost {
    fn hostname(&self) -> String {
        // nix reads into a 256-byte buffer, above every host's limit (64 bytes on Linux,
        // 255 on macOS), and that buffer is valid, so the call cannot fail.
        nix::unistd::gethostname()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn which(&self, program: &str, path: Option<&str>) -> Option<String> {
        let path = path.map_or_else(|| std::env::var_os("PATH"), |path| Some(path.into()))?;
        which_in(program, &path)
    }

    fn home(&self) -> Option<String> {
        home_from(std::env::var_os(if cfg!(windows) {
            "USERPROFILE"
        } else {
            "HOME"
        }))
    }
}

/// A home directory variable's `value` as text; `None` when it is unset, empty or not UTF-8.
fn home_from(value: Option<OsString>) -> Option<String> {
    value
        .and_then(|value| value.into_string().ok())
        .filter(|home| !home.is_empty())
}

/// The first `<dir>/<program>` that is a regular file with an execute bit, symlinks
/// followed, over the directories of `path` in order. An empty or relative entry is
/// skipped, since it would resolve against the daemon's working directory, not the run's.
/// `None` when no directory holds one, or the first that does has a path that is not UTF-8.
fn which_in(program: &str, path: &OsStr) -> Option<String> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable_file(candidate))
        .map(OsString::from)
        .and_then(|found| found.into_string().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// Writes `dir/name` with `mode`, creating `dir`.
    fn program(dir: &Path, name: &str, mode: u32) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// `dirs` joined into one `PATH`, as text.
    fn path_of(dirs: &[&Path]) -> String {
        dirs.iter()
            .map(|dir| dir.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(":")
    }

    /// Every test passes its own `PATH`: `readiness`'s tests set the process's.
    fn which(program: &str, path: &str) -> Option<String> {
        SystemHost.which(program, Some(path))
    }

    #[test]
    fn which_finds_the_first_executable_in_path_order() {
        let root = tempfile::tempdir().unwrap();
        let (first, second) = (root.path().join("first"), root.path().join("second"));
        program(&first, "deploy", 0o755);
        let later = program(&second, "deploy", 0o755);
        let only_later = program(&second, "rsync", 0o700);
        let path = path_of(&[&first, &second]);
        assert_eq!(
            which("deploy", &path).as_deref(),
            first.join("deploy").to_str()
        );
        assert_eq!(which("rsync", &path).as_deref(), only_later.to_str());
        assert_eq!(
            which("deploy", &path_of(&[&second, &first])).as_deref(),
            later.to_str()
        );
        assert_eq!(which("missing", &path), None);
        assert_eq!(which("deploy", ""), None, "an empty PATH holds nothing");
    }

    #[test]
    fn which_skips_what_is_not_an_executable_file() {
        // A 0644 file and a 0755 directory under the name come first, the program after.
        let root = tempfile::tempdir().unwrap();
        let (plain, dir, real) = (
            root.path().join("plain"),
            root.path().join("dir"),
            root.path().join("real"),
        );
        program(&plain, "tool", 0o644);
        std::fs::create_dir_all(dir.join("tool")).unwrap();
        let found = program(&real, "tool", 0o755);
        assert_eq!(
            which("tool", &path_of(&[&plain, &dir, &real])).as_deref(),
            found.to_str()
        );
        assert_eq!(which("tool", &path_of(&[&plain, &dir])), None);
    }

    #[test]
    fn which_gives_a_symlink_s_own_path() {
        let root = tempfile::tempdir().unwrap();
        let target = program(&root.path().join("opt"), "tool-1.2", 0o755);
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        symlink(&target, bin.join("tool")).unwrap();
        symlink(root.path().join("gone"), bin.join("dangling")).unwrap();
        assert_eq!(
            which("tool", &path_of(&[&bin])).as_deref(),
            bin.join("tool").to_str(),
            "followed to check it, but not resolved"
        );
        assert_eq!(which("dangling", &path_of(&[&bin])), None);
    }

    #[test]
    fn which_skips_empty_and_relative_entries() {
        let root = tempfile::tempdir().unwrap();
        let here = program(&root.path().join("here"), "tool", 0o755);
        // A relative entry that resolves, from the test's own working directory, to the
        // directory holding the program: skipping it is what keeps it unfound.
        let cwd = std::env::current_dir().unwrap();
        let up = "../".repeat(cwd.components().count() - 1);
        let below_root = root.path().join("here");
        let below_root = below_root.strip_prefix("/").unwrap().to_str().unwrap();
        let relative = format!("{up}{below_root}");
        assert!(Path::new(&relative).is_relative());
        assert!(
            is_executable_file(&Path::new(&relative).join("tool")),
            "{relative} reaches the program"
        );
        assert_eq!(which("tool", &relative), None);
        assert_eq!(which("tool", &format!(":{relative}:")), None);
        let absolute = root.path().join("here");
        assert_eq!(
            which("tool", &format!("::{relative}:{}", absolute.display())).as_deref(),
            here.to_str()
        );
    }

    #[test]
    fn which_finds_a_program_under_spaces_and_non_ascii() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("my tools — 日本");
        let found = program(&dir, "déploy-✓", 0o755);
        assert_eq!(
            which("déploy-✓", &path_of(&[&dir])).as_deref(),
            found.to_str()
        );
    }

    #[test]
    fn which_is_none_when_the_first_match_s_path_is_not_utf8() {
        let root = tempfile::tempdir().unwrap();
        let mut bytes = root.path().as_os_str().as_bytes().to_vec();
        bytes.extend_from_slice(b"/bin-\xff");
        let odd = PathBuf::from(OsStr::from_bytes(&bytes));
        program(&odd, "tool", 0o755);
        let fine = program(&root.path().join("fine"), "tool", 0o755);
        let mut path = bytes.clone();
        path.push(b':');
        path.extend_from_slice(root.path().join("fine").as_os_str().as_bytes());
        assert_eq!(which_in("tool", OsStr::from_bytes(&path)), None);
        let mut reversed = root.path().join("fine").into_os_string().into_vec();
        reversed.push(b':');
        reversed.extend_from_slice(&bytes);
        assert_eq!(
            which_in("tool", OsStr::from_bytes(&reversed)).as_deref(),
            fine.to_str()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hostname_is_the_kernel_s_name() {
        let kernel = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(SystemHost.hostname(), kernel.trim_end());
        assert_ne!(SystemHost.hostname(), "");
    }

    #[test]
    fn the_passwd_home_is_an_absolute_path() {
        let home = passwd_home().expect("the test's user has a passwd entry");
        assert!(home.is_absolute(), "{}", home.display());
    }

    #[test]
    fn home_is_a_set_non_empty_utf8_value() {
        assert_eq!(home_from(None), None);
        assert_eq!(home_from(Some(OsString::new())), None);
        assert_eq!(
            home_from(Some("/home/ünï 日本".into())).as_deref(),
            Some("/home/ünï 日本")
        );
        let odd = OsString::from_vec(b"/home/\xffbuild".to_vec());
        assert_eq!(home_from(Some(odd)), None);
    }
}
