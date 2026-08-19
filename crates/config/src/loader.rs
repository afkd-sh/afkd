//! Reading source text by path — and listing a directory's files, for a patterned
//! `include` — abstracted so includes resolve from the filesystem in production and
//! from an in-memory map in tests.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// Reads a file's text by path, and lists a directory's readable files.
///
/// Implementations only read; path *resolution* (joining an include against the
/// referencing file's directory, normalizing `.`/`..`) is done by the parser so
/// the same rule applies to every loader. A loader returns `None` when the path
/// cannot be read, which the parser maps to the appropriate [`crate::ConfigError`].
pub trait SourceLoader {
    /// Read the file at `path`, or `None` if it cannot be read.
    fn read(&self, path: &Path) -> Option<String>;

    /// Entry names directly in `dir` that are readable as files, or `None` if `dir`
    /// cannot be listed. Order is unspecified — the caller sorts, since neither a
    /// real `read_dir` (hash order on ext4) nor a hash map iterates deterministically.
    /// A directory entry is never yielded: an `include` may only ever hand the parser
    /// a file.
    fn list_dir(&self, dir: &Path) -> Option<Vec<OsString>>;
}

/// Reads source text from the real filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsLoader;

impl SourceLoader for FsLoader {
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn list_dir(&self, dir: &Path) -> Option<Vec<OsString>> {
        let entries = std::fs::read_dir(dir).ok()?;
        Some(
            entries
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    // `metadata` follows symlinks (unlike `DirEntry::file_type`): a
                    // `conf.d` of symlinks is the standard drop-in idiom, and a broken
                    // link or a symlinked directory then drops out here as "not a file".
                    let meta = std::fs::metadata(entry.path()).ok()?;
                    meta.is_file().then(|| entry.file_name())
                })
                .collect(),
        )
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

    /// Derived from the key set: every registered path whose parent normalizes to
    /// `dir`. An in-memory directory therefore exists exactly when it holds a file —
    /// there are no empty ones — so an unknown *and* an empty directory both answer
    /// `None`, which is what lets an in-crate test drive the missing-directory fault
    /// with no temp tree. A real empty directory (`Some(vec![])`) is [`FsLoader`]'s.
    fn list_dir(&self, dir: &Path) -> Option<Vec<OsString>> {
        let key = normalize(dir);
        let names: Vec<OsString> = self
            .files
            .keys()
            .filter(|path| path.parent().map(normalize).as_ref() == Some(&key))
            .filter_map(|path| path.file_name().map(|n| n.to_os_string()))
            .collect();
        (!names.is_empty()).then_some(names)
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
    fn memory_loader_lists_a_directory_from_its_key_set() {
        let loader = MemoryLoader::new()
            .with("cfg/conf.d/10-a.conf", "")
            .with("cfg/conf.d/2-b.conf", "")
            .with("cfg/conf.d/nested/deep.conf", "")
            .with("root.conf", "");
        // Only the entries directly in the directory, and the un-normalized spelling
        // of the same directory answers identically.
        for spelling in ["cfg/conf.d", "cfg/./conf.d", "cfg/x/../conf.d"] {
            let mut names = loader.list_dir(Path::new(spelling)).unwrap();
            names.sort();
            assert_eq!(names, ["10-a.conf", "2-b.conf"], "listing {spelling}");
        }
        // A root-level key answers for `.`: `normalize("")` is `.`, so no special case.
        assert_eq!(loader.list_dir(Path::new(".")).unwrap(), ["root.conf"]);
        // An in-memory directory exists exactly when it holds a file.
        assert_eq!(loader.list_dir(Path::new("cfg/absent")), None);
        assert_eq!(MemoryLoader::new().list_dir(Path::new(".")), None);
    }

    #[test]
    fn fs_loader_lists_only_readable_files() {
        // The real `read_dir` path: a directory entry, a broken symlink and a symlinked
        // directory must never be handed to the parser; a symlink to a file must be, as
        // a `conf.d` of symlinks is the standard drop-in shape. A hidden entry IS listed
        // — the loader reports what is there, and the dotfile rule is the expansion's.
        let root = std::env::temp_dir().join(format!("afkd-list-dir-{}", std::process::id()));
        let dir = root.join("conf.d");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("10-agents.conf"), "").unwrap();
        std::fs::write(dir.join(".draft.conf"), "").unwrap();
        std::fs::write(root.join("target.conf"), "").unwrap();
        std::fs::create_dir_all(dir.join("nested.conf")).unwrap();
        std::os::unix::fs::symlink(root.join("target.conf"), dir.join("link.conf")).unwrap();
        std::os::unix::fs::symlink(root.join("absent.conf"), dir.join("broken.conf")).unwrap();
        std::os::unix::fs::symlink(&root, dir.join("up.conf")).unwrap();

        let loader = FsLoader;
        let mut names = loader.list_dir(&dir).unwrap();
        names.sort();
        assert_eq!(names, [".draft.conf", "10-agents.conf", "link.conf"]);

        // A real directory with no entries lists as empty — distinct from unlistable.
        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(loader.list_dir(&empty), Some(Vec::new()));
        // An absent directory cannot be listed at all.
        assert_eq!(loader.list_dir(&dir.join("absent")), None);
        // A plain file is not a directory either.
        assert_eq!(loader.list_dir(&dir.join("10-agents.conf")), None);

        std::fs::remove_dir_all(&root).unwrap();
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
