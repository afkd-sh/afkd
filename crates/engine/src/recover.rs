//! A thread-local marker letting a thread that recovers its own panics tell a global
//! panic hook to stand down. `catch_unwind` does not suppress the hook, which still runs
//! mid-unwind, and the interactive front-end's hook tears the terminal down on any panic
//! on any thread; a trigger catching its own panic to keep polling would otherwise
//! corrupt a live session.

use std::cell::Cell;
use std::marker::PhantomData;
use std::panic::{self, AssertUnwindSafe};

thread_local! {
    /// Nesting depth of active [`RecoveryScope`]s on this thread; a counter so an inner scope
    /// leaving does not clear an outer one.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// An RAII guard marking the current thread as recovering its own panics for its
/// lifetime. `!Send`, since the marker is thread-local.
#[derive(Debug)]
pub struct RecoveryScope {
    _not_send: PhantomData<*const ()>,
}

impl RecoveryScope {
    /// Marks the current thread as recovering until the returned guard drops; nests.
    #[must_use]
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

/// Whether a panic unwinding on this thread now is about to be caught, so a global panic
/// hook should skip its process-wide side effects.
#[must_use]
pub fn recovering() -> bool {
    DEPTH.with(|d| d.get() > 0)
}

/// Renders a caught panic payload as a readable line. Rust's common panic payloads
/// are `&str` / `String`; anything else falls back to a generic note.
#[must_use]
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Runs one phase, returning a panic out of it as the reason `panicked: <message>`, caught
/// inside a [`RecoveryScope`] so a front-end's panic hook stands down.
///
/// The caller vouches that what `phase` borrows is sound to use after a panic: afkd's shared
/// locks go through `sync::lock`, which recovers a poisoned one, and after a caught panic the
/// caller only records the fault and moves on.
///
/// # Errors
///
/// `panicked: <message>` when `phase` panics.
pub fn recovered<T>(phase: impl FnOnce() -> T) -> Result<T, String> {
    let _recover = RecoveryScope::enter();
    panic::catch_unwind(AssertUnwindSafe(phase))
        .map_err(|payload| format!("panicked: {}", panic_message(payload.as_ref())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_nest_so_an_inner_leave_keeps_an_outer_active() {
        assert!(!recovering(), "a thread starts out not recovering");
        let outer = RecoveryScope::enter();
        {
            let _inner = RecoveryScope::enter();
            assert!(recovering());
        }
        // The inner scope left, but the outer one is still live.
        assert!(recovering(), "the outer scope keeps the thread recovering");
        drop(outer);
        assert!(!recovering(), "the marker clears once the last scope drops");
    }

    #[test]
    fn panic_message_renders_string_and_non_string_payloads() {
        // The common `&str`/`String` panic payloads render verbatim; any other payload type
        // (here an `i32`) falls back to the generic note rather than being lost.
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&"boom".to_owned()), "boom");
        assert_eq!(panic_message(&42i32), "non-string panic payload");
    }

    #[test]
    fn recovered_turns_a_panic_into_its_reason_inside_a_recovery_scope() {
        assert_eq!(recovered(|| 7), Ok(7));
        let panicked = recovered::<()>(|| {
            // The scope is live while the phase runs, so a front-end's hook stands down.
            assert!(recovering(), "the phase runs recovering");
            panic!("boom")
        });
        assert_eq!(panicked, Err("panicked: boom".to_owned()));
        assert_eq!(
            recovered::<()>(|| panic::panic_any(42_i32)),
            Err("panicked: non-string panic payload".to_owned())
        );
        assert!(!recovering(), "the scope ends with the phase");
    }
}
