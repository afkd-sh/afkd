//! One shared atomic-JSON write, so the persisted-state modules don't each carry
//! their own copy of the temp-file+rename dance.

use std::path::Path;

use serde::Serialize;

/// Writes `bytes` to `path` through a sibling temp file and a rename, so a reader never sees
/// a half-written file. Best-effort: callers use it for state they can afford to lose.
pub(crate) fn write_atomic_json(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// [`write_atomic_json`] of `value`, pretty-printed with a trailing newline, since operators
/// `cat` these files.
pub(crate) fn write_pretty_json(path: &Path, value: &impl Serialize) {
    let mut json = serde_json::to_string_pretty(value).unwrap_or_default();
    json.push('\n');
    write_atomic_json(path, json.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_replaces_the_target_wholesale_or_is_a_silent_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        write_atomic_json(&path, b"{\"n\":1}");

        assert_eq!(std::fs::read(&path).unwrap(), b"{\"n\":1}");
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the rename should have consumed the temp file"
        );

        // The point of write-temp-then-rename over an in-place write: a *shorter* snapshot
        // replaces a longer one with no tail of the old file left behind. Both payloads are
        // multi-byte-realistic (a service name with wide characters, so the shrink is more
        // than one byte) and the shorter one is a strict prefix-shape of the longer, which
        // is exactly the case a truncate-less in-place write would corrupt into valid-looking
        // JSON followed by garbage.
        let long =
            r#"{"services":[{"name":"デプロイ","state":"busy","breadcrumb":"in_worktree"}]}"#;
        write_atomic_json(&path, long.as_bytes());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), long);

        let short = r#"{"services":[]}"#;
        write_atomic_json(&path, short.as_bytes());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            short,
            "the shorter payload must be the whole file — no tail of the previous write",
        );
        assert!(!path.with_extension("json.tmp").exists());

        let path = dir.path().join("gone").join("state.json");

        // Parent doesn't exist: the write fails, and best-effort means no panic
        // and no target file left behind.
        write_atomic_json(&path, b"{}");

        assert!(!path.exists());
    }
}
