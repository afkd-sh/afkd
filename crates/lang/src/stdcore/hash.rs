//! The SHA-256 of a text, `str.sha256`'s (reference §14.13), shared by a run and a call at load:
//! the digest of its UTF-8 bytes, as the 64 lowercase hex digits `sha256sum` prints.

use sha2::{Digest, Sha256};

/// The SHA-256 of `text`'s UTF-8 bytes, exactly as they are, in lowercase hex.
#[must_use]
pub fn sha256_text(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_text_hashes_the_bytes_as_sha256sum_does() {
        // Each digest is `printf %s <text> | sha256sum`: no newline is added.
        for (text, digest) in [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "日本 ✓",
                "c6fdf59212b060b3987c3ea4ccb94d60bdd17b21faf2bc99be823925b6ef1564",
            ),
        ] {
            assert_eq!(sha256_text(text), digest, "{text:?}");
        }
    }
}
