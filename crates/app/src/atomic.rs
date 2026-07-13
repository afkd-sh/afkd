//! One shared atomic-JSON write, so the persisted-state modules don't each carry
//! their own copy of the temp-file+rename dance.

use std::path::Path;

/// Write `bytes` to `path` atomically (sibling temp file + rename), best-effort.
///
/// The bytes land in `path.with_extension("json.tmp")` first, then rename over
/// `path` so a reader never sees a half-written file. Every error is ignored —
/// callers use this for state they can afford to lose on a crashed write — so it
/// returns nothing.
pub(crate) fn write_atomic_json(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_target_and_consumes_the_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        write_atomic_json(&path, b"{\"n\":1}");

        assert_eq!(std::fs::read(&path).unwrap(), b"{\"n\":1}");
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the rename should have consumed the temp file"
        );
    }

    #[test]
    fn missing_parent_dir_is_a_silent_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone").join("state.json");

        // Parent doesn't exist: the write fails, and best-effort means no panic
        // and no target file left behind.
        write_atomic_json(&path, b"{}");

        assert!(!path.exists());
    }
}
