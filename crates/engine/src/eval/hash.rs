//! `core:hash`'s digests (lang-v2 §14.13): the SHA-256 of a text's UTF-8 bytes or of a
//! reader's bytes, as the 64 lowercase hex digits `sha256sum` prints. A reader is hashed
//! in pieces, through `io::copy`'s fixed buffer, so its bytes are never held whole.

use std::io;

use sha2::{Digest, Sha256};

/// The SHA-256 of `text`'s UTF-8 bytes, exactly as they are, in lowercase hex.
pub(super) fn sha256_text(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// The SHA-256 of every byte `reader` gives, read in pieces until its end, in lowercase hex.
///
/// # Errors
///
/// Returns the first [`io::Error`] a read fails with, other than `Interrupted`, which is
/// retried.
pub(super) fn sha256_read(mut reader: impl io::Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut reader, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NIST's SHA-256 of one million `a`s (FIPS 180-2, appendix B.3).
    const MILLION_A: &str = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";

    /// A reader of `left` `a`s made as they are asked for, which records how many bytes
    /// each read asked for.
    struct Counting {
        left: usize,
        asked: Vec<usize>,
    }

    impl io::Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.asked.push(buf.len());
            let n = buf.len().min(self.left);
            buf[..n].fill(b'a');
            self.left -= n;
            Ok(n)
        }
    }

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

    #[test]
    fn sha256_read_streams_in_pieces() {
        // A million bytes come through many small reads, none near the whole, and hash to
        // the same digest as the bytes at once.
        let mut reader = Counting {
            left: 1_000_000,
            asked: Vec::new(),
        };
        assert_eq!(sha256_read(&mut reader).unwrap(), MILLION_A);
        assert_eq!(sha256_text(&"a".repeat(1_000_000)), MILLION_A);
        assert!(
            reader.asked.len() >= 16,
            "read in {} pieces",
            reader.asked.len()
        );
        let largest = reader.asked.iter().max().copied().unwrap_or_default();
        assert!(largest <= 64 * 1024, "a read asked for {largest} bytes");
    }

    #[test]
    fn sha256_read_hands_back_a_failed_read() {
        struct Locked;
        impl io::Read for Locked {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "permission denied",
                ))
            }
        }
        let err = sha256_read(Locked).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
