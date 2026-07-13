//! afkd **forge base layer**: the vendor-blind drive scaffold the gitea/github/
//! gitlab trigger providers share byte-for-byte.
//!
//! Each forge vendor crate is a structural sibling (a `client.rs` HTTP seam, a
//! `common.rs` drive helper, `settings.rs`, and two triggers). A slice of
//! `common.rs` is genuinely vendor-blind — it depends only on `afkd_engine` + std
//! and names no vendor concept: the per-attempt [`RunFileLog`], the run-name mint
//! ([`unit_run_name`]), the poison-recovering [`lock`], the panic-payload
//! renderer ([`panic_message`]), and the fixed scratch/run filenames
//! ([`RUN_LOG_FILE`], [`TASK_FILE`], [`ISSUE_DIR`], [`NUMBER_FILE`]). Those live
//! here so the three vendors re-export one copy instead of maintaining three.
//!
//! This is the *base*, not the variant. The claim semantics — the credential
//! vocabulary, the assignee/label/state strategies, and the lifecycle-action
//! dispatch — diverge for real reasons (Gitea's replace-set assignee vs GitHub's
//! additive add/remove vs GitLab's id-set, by-id vs by-name label removal, the
//! `me: &str` vs `me: &User` identity) and stay in each vendor's `common.rs`
//! (ADR-0006: the core names no vendor). The crate DAG points one way:
//! `engine ◀ forge ◀ {gitea,github,gitlab} ◀ app` — above the core, below `app`,
//! never a core crate.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::path::Path;
use std::sync::{Arc, Mutex};

use afkd_engine::log::RunFileTee;
use afkd_engine::logclock::LogClock;
use afkd_engine::runname::{run_name, RunKind};

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `prompt file` step referencing it by its literal path).
pub const TASK_FILE: &str = "task.md";

/// The per-run transcript afkd writes inside each attempt's run directory
/// (ADR-0050 §3, as amended): a fixed name, since the dir already carries the
/// timestamp, kind/id, and attempt. Reserved — no agent artifact may claim it.
pub const RUN_LOG_FILE: &str = "run.log";

/// The scratch sub-location holding the bare issue number/iid (issue trigger), so
/// the bundled skills can find which issue a run belongs to.
pub const ISSUE_DIR: &str = "issue";

/// The file under the issue/PR/MR scratch sub-location holding the bare number.
pub const NUMBER_FILE: &str = "number";

/// Lock a mutex, recovering the guard if a previous holder panicked (the guarded
/// state is plain data, so a poisoned lock carries no torn invariant). Used by the
/// triggers' test doubles to serialize their scripted state.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Mint the per-attempt run name for a unit-driven fire (ADR-0050 §5): the
/// `<yymmdd>-<hhmmss>-<kind>-<id>-<attempt>` grammar off `clock`, with the same-second
/// conflict rule stat-ing candidate dirs under `scratch_root`. `id` is the bare
/// issue/pr number (already filesystem-safe); `kind` is the per-trigger constant.
pub fn unit_run_name(
    clock: &dyn LogClock,
    scratch_root: &Path,
    kind: &'static str,
    id: String,
    attempt: u32,
) -> String {
    run_name(
        clock.now_local(),
        &RunKind::Unit { kind, id, attempt },
        |candidate| scratch_root.join(candidate).exists(),
    )
}

/// A per-attempt file-log guard (ADR-0050 §3/§4): [`open`](Self::open) creates
/// `<scratch_root>/<name>/run.log` (*inside* the run dir the caller has just prepared)
/// and installs it into the per-service tee; [`Drop`] clears the tee so the handle is
/// closed at attempt end even on a fault. A no-op when no tee is wired (the `validate`/`doctor`
/// build, which never fires) or the file cannot be created (best-effort — a run is never
/// faulted by a missing transcript).
pub struct RunFileLog<'a>(Option<&'a RunFileTee>);

impl<'a> RunFileLog<'a> {
    /// Open and install this attempt's `run.log` into `tee`, if a tee is wired.
    pub fn open(tee: Option<&'a Arc<RunFileTee>>, scratch_root: &Path, name: &str) -> Self {
        if let Some(tee) = tee {
            let path = scratch_root.join(name).join(RUN_LOG_FILE);
            if let Ok(file) = std::fs::File::create(&path) {
                tee.install(Box::new(file));
                return Self(Some(tee));
            }
        }
        Self(None)
    }
}

impl Drop for RunFileLog<'_> {
    fn drop(&mut self) {
        if let Some(tee) = self.0 {
            tee.clear();
        }
    }
}

/// Render a caught panic payload as a readable line. Rust's common panic payloads
/// are `&str` / `String`; anything else falls back to a generic note.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_message_renders_string_and_non_string_payloads() {
        // The common `&str`/`String` panic payloads render verbatim; any other payload type
        // (here an `i32`) falls back to the generic note rather than being lost.
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&"boom".to_string()), "boom");
        assert_eq!(panic_message(&42i32), "non-string panic payload");
    }
}
