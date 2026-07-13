//! The crate's one poison-recovering lock helper.
//!
//! Every adapter here that guards state behind a `Mutex` (the fswatch receiver,
//! the subprocess process-group table, the webhook route registry) needs the
//! same primitive: take the lock, and recover the guard if a previous holder
//! panicked. The data behind each of these locks is a plain flag/`Vec`/table
//! carrying no torn invariant, so recovering the guard is correct — and it keeps
//! the crate free of `unwrap`/`expect` on a fallible path (its
//! `#![deny(clippy::unwrap_used)]`). This is concrete synchronization
//! implementation, not a seam the engine defines, so it lives in its own leaf
//! module (mirroring [`afkd_engine::sync`]) rather than in `lib.rs`.

use std::sync::{Mutex, MutexGuard};

/// Lock a mutex, recovering the guard even if a previous holder panicked.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn lock_recovers_a_poisoned_guard() {
        // Poison the mutex: a thread panics while holding it.
        let m = Arc::new(Mutex::new(7));
        let poisoner = Arc::clone(&m);
        std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the lock");
        })
        .join()
        .expect_err("the poisoning thread panics");
        assert!(m.is_poisoned());

        // The helper still yields the guard, with the data intact.
        assert_eq!(*lock(&m), 7);
    }
}
