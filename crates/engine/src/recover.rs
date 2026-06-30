//! A thread-local marker letting a thread that recovers its own panics tell a
//! process-global panic hook to stand down for that panic.
//!
//! `catch_unwind` catches the *unwind*, but it does **not** suppress the panic
//! hook: the installed hook still runs on the panicking thread, mid-unwind,
//! before the `Err` reaches the catcher. That is a problem when the hook has a
//! process-wide side effect — the interactive front-end installs a global hook
//! that tears the terminal down (leaves the alternate screen, disables raw mode)
//! on *any* panic on *any* thread. A service thread that catches its own panic to
//! keep running (the trello trigger keeping its poll loop alive, ADR-0024) would
//! otherwise trip that hook and corrupt a still-live session.
//!
//! This leaf is OS-free and front-end-blind: a self-recovering thread wraps its
//! `catch_unwind` in a [`RecoveryScope`], and whoever installs a global panic
//! hook consults [`recovering`] to skip its teardown for that panic. Defined here
//! (not in the front-end) so the lower-level service crates can mark a recovery
//! window without depending on the terminal layer.

use std::cell::Cell;
use std::marker::PhantomData;

thread_local! {
    /// Nesting depth of active [`RecoveryScope`]s on this thread. A counter (not a
    /// bool) so an inner scope leaving does not clear an outer one.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// An RAII guard marking the current thread as recovering its own panics for the
/// guard's lifetime. A panic that unwinds while a `RecoveryScope` is live is one
/// the thread is about to catch, so a global panic hook should stand down rather
/// than apply a process-wide teardown (see the module docs).
///
/// Bound to the thread that created it (`!Send`/`!Sync`): the marker is
/// thread-local, so the guard must drop on the same thread it entered.
pub struct RecoveryScope {
    _not_send: PhantomData<*const ()>,
}

impl RecoveryScope {
    /// Mark the current thread as recovering until the returned guard drops.
    /// Nests: each `enter` increments the depth and its drop decrements it, so the
    /// thread reads as recovering until the outermost scope leaves.
    pub fn enter() -> Self {
        DEPTH.with(|d| d.set(d.get() + 1));
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for RecoveryScope {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Whether the current thread is inside a [`RecoveryScope`] — i.e. a panic
/// unwinding on this thread right now is about to be caught and turned into a
/// diagnostic. A process-global panic hook consults this to skip side effects
/// (e.g. restoring a shared terminal) that would corrupt a still-running session.
pub fn recovering() -> bool {
    DEPTH.with(|d| d.get() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_by_default() {
        assert!(!recovering());
    }

    #[test]
    fn a_scope_marks_the_thread_recovering_until_it_drops() {
        assert!(!recovering());
        {
            let _scope = RecoveryScope::enter();
            assert!(recovering());
        }
        assert!(!recovering(), "the marker clears once the scope drops");
    }

    #[test]
    fn scopes_nest_so_an_inner_leave_keeps_an_outer_active() {
        let outer = RecoveryScope::enter();
        {
            let _inner = RecoveryScope::enter();
            assert!(recovering());
        }
        // The inner scope left, but the outer one is still live.
        assert!(recovering(), "the outer scope keeps the thread recovering");
        drop(outer);
        assert!(!recovering());
    }
}
