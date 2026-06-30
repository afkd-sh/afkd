//! Reading source text by path, abstracted so includes resolve from the
//! filesystem in production and from an in-memory map in tests.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

/// Reads a file's text by path.
///
/// Implementations only read; path *resolution* (joining an include against the
/// referencing file's directory, normalizing `.`/`..`) is done by the parser so
/// the same rule applies to every loader. A loader returns `None` when the path
/// cannot be read, which the parser maps to the appropriate [`crate::ConfigError`].
pub trait SourceLoader {
    /// Read the file at `path`, or `None` if it cannot be read.
    fn read(&self, path: &Path) -> Option<String>;
}

/// Reads source text from the real filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsLoader;

impl SourceLoader for FsLoader {
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
}

/// An in-memory loader backed by a path→text map, for tests.
///
/// Keys are normalized with [`normalize`] on insert and lookup so callers may
/// register files under convenient relative paths.
#[derive(Debug, Clone, Default)]
pub struct MemoryLoader {
    files: HashMap<PathBuf, String>,
}

impl MemoryLoader {
    /// Create an empty loader.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `text` at `path` (normalized), returning `self` for chaining.
    pub fn with(mut self, path: impl AsRef<Path>, text: impl Into<String>) -> Self {
        self.files.insert(normalize(path.as_ref()), text.into());
        self
    }
}

impl SourceLoader for MemoryLoader {
    fn read(&self, path: &Path) -> Option<String> {
        self.files.get(&normalize(path)).cloned()
    }
}

/// Lexically normalize a path: resolve `.` and `..` and drop redundant
/// separators without touching the filesystem. This keeps cycle-detection
/// identity stable and lets the in-memory loader work without real files.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Resolve an include `target` written inside a file whose own path is `from`,
/// relative to that file's directory. Absolute targets are taken as-is.
pub fn resolve_include(from: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        return normalize(target);
    }
    let base = from.parent().unwrap_or_else(|| Path::new("."));
    normalize(&base.join(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_resolves_dot_and_dotdot() {
        assert_eq!(normalize(Path::new("a/./b/../c")), PathBuf::from("a/c"));
        assert_eq!(normalize(Path::new("./x.conf")), PathBuf::from("x.conf"));
    }

    #[test]
    fn include_resolves_relative_to_referencing_file() {
        let got = resolve_include(Path::new("cfg/main.conf"), Path::new("agents.conf"));
        assert_eq!(got, PathBuf::from("cfg/agents.conf"));
    }

    #[test]
    fn include_relative_climbs_out_of_subdir() {
        let got = resolve_include(Path::new("cfg/sub/a.conf"), Path::new("../b.conf"));
        assert_eq!(got, PathBuf::from("cfg/b.conf"));
    }

    #[test]
    fn memory_loader_reads_registered_files() {
        let l = MemoryLoader::new().with("a/b.conf", "hi");
        assert_eq!(l.read(Path::new("a/./b.conf")).as_deref(), Some("hi"));
        assert_eq!(l.read(Path::new("missing.conf")), None);
    }

    #[test]
    fn normalize_keeps_leading_dotdot_and_collapses_to_dot() {
        // A leading `..` (no normal component to pop) is preserved.
        assert_eq!(normalize(Path::new("../a")), PathBuf::from("../a"));
        // `..` that cancels its preceding normal component, leaving nothing,
        // collapses to `.` rather than the empty path.
        assert_eq!(normalize(Path::new("a/..")), PathBuf::from("."));
        // A purely `.`-only path likewise collapses to `.`.
        assert_eq!(normalize(Path::new("./.")), PathBuf::from("."));
    }

    #[test]
    fn include_with_an_absolute_target_is_taken_as_is() {
        // An absolute include target ignores the referencing file's directory.
        let got = resolve_include(Path::new("cfg/main.conf"), Path::new("/etc/afkd/x.conf"));
        assert_eq!(got, PathBuf::from("/etc/afkd/x.conf"));
    }

    #[test]
    fn fs_loader_reads_a_real_file_and_misses_an_absent_one() {
        // Exercise the real-filesystem read path through a temp file.
        let dir = std::env::temp_dir();
        let path = dir.join(format!("afkd-loader-test-{}.conf", std::process::id()));
        std::fs::write(&path, "hello fs").unwrap();
        let loader = FsLoader;
        assert_eq!(loader.read(&path).as_deref(), Some("hello fs"));
        std::fs::remove_file(&path).unwrap();
        // An absent path reads as None, not a panic.
        assert_eq!(loader.read(&path), None);
    }
}
