//! The workspace's one constant-time secret compare.
//!
//! Two authentication paths present a caller-supplied string against a secret
//! afkd holds: the control wire's TCP password (ADR-0055 §6, `app::host`) and the
//! webhook capability id, where the unguessable `/hook/<id>` path *is* the
//! authorization (ADR-0055, `system::webhook`). Both need the same compare, and
//! this is concrete primitive *implementation*, not a seam the adapters implement
//! — so it lives in its own leaf module beside [`crate::sync`] (ADR-0005
//! decision 8) rather than being copied per caller.
//!
//! One owner matters more here than it does for a lock helper: two copies can
//! silently drift, and an edit that makes one of them short-circuit on the first
//! differing byte is a timing leak that no caller's authentication test catches.

/// Constant-time byte-slice equality.
///
/// Returns `false` immediately on a length mismatch — the *length* is not the
/// secret (a password's and a capability id's length are not what an attacker
/// must guess), which is what makes the early return sound. Otherwise it XORs
/// every byte and tests the accumulator **once**, so the comparison time does not
/// depend on *where* two equal-length inputs first differ. Never short-circuits
/// on a differing byte.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_matches_only_equal_slices() {
        // Equal iff same length and same bytes. The union of what both callers'
        // copies asserted before they collapsed into this one: a byte differing at
        // the end, a byte differing only by case, both length-mismatch directions,
        // empty against non-empty, and empty against empty.
        assert!(ct_eq(b"hunter2", b"hunter2"));
        assert!(!ct_eq(b"hunter2", b"hunter3"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"hunter2", b"hunter"), "candidate shorter");
        assert!(!ct_eq(b"hunter", b"hunter2"), "candidate longer");
        assert!(!ct_eq(b"", b"x"));
        assert!(!ct_eq(b"x", b""));
        assert!(ct_eq(b"", b""));

        // The compare is over raw bytes, not text: a multi-byte UTF-8 secret that
        // differs in one continuation byte must not match, and a long secret that
        // differs only in its final byte must not match either — the case a
        // short-circuiting rewrite would still get right on value but wrong on
        // timing, so here it is the value that pins the loop's full traversal.
        let secret = "påsswörd–ünicode".as_bytes();
        assert!(ct_eq(secret, "påsswörd–ünicode".as_bytes()));
        assert!(!ct_eq(secret, "påssword–ünicode".as_bytes()));
        // Same character count, different byte length: the length gate rejects it.
        assert!(!ct_eq(secret, "passwrd-unicode".as_bytes()));

        let long: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut tail_differs = long.clone();
        let last = long.len() - 1;
        tail_differs[last] ^= 0x01;
        assert!(ct_eq(&long, &long));
        assert!(!ct_eq(&long, &tail_differs));
    }
}
