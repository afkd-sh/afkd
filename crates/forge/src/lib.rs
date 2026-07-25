//! afkd **forge base layer**: the vendor-blind drive the gitea/github/gitlab
//! trigger providers share.
//!
//! Each forge vendor crate is a structural sibling (a `client.rs` HTTP seam, a
//! `common.rs` claim helper, `settings.rs`, and two triggers). Three slices of that
//! are genuinely vendor-blind — they depend only on `afkd_config`/`afkd_engine` +
//! std (plus the HTTP agent) and name no vendor concept, so they live here and the
//! three vendors use one copy instead of maintaining three:
//!
//! - the **unit-drive spine** ([`drive`]): the whole poll → claim → attempt →
//!   terminal-lifecycle loop, as [`UnitTrigger`] over a per-vendor [`ForgeUnits`]
//!   half — the identity resolve, the stale-claim reap (ADR-0059), the claim
//!   journalling, the §5 run-name mint, the scratch layout write, the attempt bound
//!   and its three-way [`UnitOutcome`], the caught-panic path, and the poll cadence;
//! - the **drive scaffold** off `common.rs`: the per-attempt [`RunFileLog`], the
//!   run-name mint ([`unit_run_name`]), the poison-recovering [`lock`], the
//!   panic-payload renderer ([`panic_message`]), the feedback-section renderer
//!   ([`render_feedback_section`]), and the fixed scratch/run filenames
//!   ([`RUN_LOG_FILE`], [`TRACE_FILE`], [`TASK_FILE`], [`ISSUE_DIR`], [`NUMBER_FILE`]);
//! - the **HTTP spine** off `client.rs` ([`http`]): the timeout-configured agent,
//!   absolute-URL construction off an already-resolved API root, auth-header
//!   stamping, the send-and-decode path, the JSON extraction helpers and the
//!   status/transport/decode error mapping — plus path-segment percent-encoding
//!   and the shared timestamp reader ([`rfc3339`]).
//!
//! This is the *base*, not the variant. What stays per-vendor is what genuinely
//! diverges: the eligibility rule and the target iteration (one repo, an org's
//! repos, a project), the claim semantics — the credential vocabulary, the
//! assignee/label/state strategies, and the lifecycle-action dispatch (Gitea's
//! replace-set assignee vs GitHub's additive add/remove vs GitLab's id-set, by-id
//! vs by-name label removal, the login vs user-record identity) — and the brief.
//! So does the endpoint vocabulary itself — every path, payload and query key,
//! and the host resolution that turns a configured base into an API root — which
//! is why the spine takes a *finished* root and hands the request builder back
//! (ADR-0006: the core names no vendor; a vendor's own word for itself crosses as
//! [`ForgeUnits::VENDOR`] data). The crate DAG points one way:
//! `config ◀ engine ◀ forge ◀ {gitea,github,gitlab} ◀ app` — above the core, below
//! `app`, never a core crate.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use afkd_engine::log::{JsonlTraceSink, RunFileTee};
use afkd_engine::logclock::LogClock;
use afkd_engine::runname::{run_name, RunKind};

pub mod drive;
pub mod http;
pub mod rfc3339;

pub use drive::{Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `prompt file` step referencing it by its literal path).
pub const TASK_FILE: &str = "task.md";

/// The per-run transcript afkd writes inside each attempt's run directory
/// (ADR-0050 §3, as amended): a fixed name, since the dir already carries the
/// timestamp, kind/id, and attempt. Reserved — no agent artifact may claim it.
pub const RUN_LOG_FILE: &str = "run.log";

/// The per-run trace transcript afkd writes inside each attempt's run directory
/// (ADR-0068): one JSON line per trace event (node opened/closed), a fixed name
/// beside [`RUN_LOG_FILE`] since the dir already carries the timestamp/kind/id.
/// Reserved — no agent artifact may claim it.
pub const TRACE_FILE: &str = "trace.jsonl";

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

/// A per-attempt file guard (ADR-0050 §3/§4, ADR-0068): [`open`](Self::open) creates
/// `<scratch_root>/<name>/run.log` (*inside* the run dir the caller has just prepared) and
/// installs it into the per-service tee, and arms the fire's `trace.jsonl` on the
/// per-service trace sink beside it; [`Drop`] clears both so the handles are closed at
/// attempt end even on a fault. Each leg is a no-op when its sink is unwired (the
/// `validate`/`doctor` build, which never fires) or the file cannot be created (best-effort
/// — a run is never faulted by a missing transcript). The vendor `CallerPrepared` triggers
/// own their own per-attempt dir-mint seam, so — unlike the keyless [`ServiceRunner`] path —
/// this is where the trace sink learns each fire's `trace.jsonl` target.
pub struct RunFileLog<'a> {
    tee: Option<&'a RunFileTee>,
    trace: Option<&'a JsonlTraceSink>,
}

impl<'a> RunFileLog<'a> {
    /// Open and install this attempt's `run.log` into `tee`, and arm its `trace.jsonl` on
    /// `trace`, for whichever sinks are wired. `run.log` opens eagerly; the trace file is
    /// opened **lazily** by the sink on the first emitted node (the factory does the
    /// `std::fs::File::create`, keeping the engine free of `std::fs`), so a fire that opens
    /// no node leaves no empty `trace.jsonl`.
    pub fn open(
        tee: Option<&'a Arc<RunFileTee>>,
        trace: Option<&'a Arc<JsonlTraceSink>>,
        scratch_root: &Path,
        name: &str,
    ) -> Self {
        let dir = scratch_root.join(name);
        let tee = tee.and_then(|tee| {
            let path = dir.join(RUN_LOG_FILE);
            std::fs::File::create(&path).ok().map(|file| {
                tee.install(Box::new(file));
                &**tee
            })
        });
        let trace = trace.map(|trace| {
            let path = dir.join(TRACE_FILE);
            trace.install(Box::new(move || {
                std::fs::File::create(&path)
                    .ok()
                    .map(|f| Box::new(f) as Box<dyn Write + Send>)
            }));
            &**trace
        });
        Self { tee, trace }
    }
}

impl Drop for RunFileLog<'_> {
    fn drop(&mut self) {
        if let Some(tee) = self.tee {
            tee.clear();
        }
        if let Some(trace) = self.trace {
            trace.clear();
        }
    }
}

/// One piece of human feedback delivered to the brief: the commenter's name
/// alongside what they said. The forges each parse an author at the filter site
/// (`login` / `username`) and used to discard it, leaving the agent an
/// undifferentiated stream; carrying it here is what lets a brief read as a thread
/// with speakers. `author` is a display handle, not an identity key — nothing
/// routes or gates on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackItem {
    /// Who said it, as the vendor names them.
    pub author: String,
    /// What they said, verbatim.
    pub body: String,
}

/// An empty slice renders `""`, so a brief with no new comments is byte-identical
/// to one written before attribution existed.
///
/// The three forge vendors share this one implementation so their briefs cannot
/// drift; Trello renders the same line shape from its own `render_comment` (it is
/// not a forge vendor and its brief has a different section structure).
pub fn render_feedback_section(heading: &str, items: &[FeedbackItem]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut s = format!("\n\n## {heading}\n");
    for item in items {
        s.push('\n');
        s.push_str(&format!("**{}:** {}", item.author, item.body.trim_end()));
        s.push('\n');
    }
    s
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

// The loopback forge the three vendor integration suites drive their real HTTP
// clients against. Gated on `feature = "testutil"` as well as `cfg(test)` so a
// vendor can reach it from its `[dev-dependencies]`; never in a release build.
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;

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

    /// A [`LogClock`](afkd_engine::logclock::LogClock) frozen at one instant — two mints
    /// against it are a same-second pair, which is exactly the conflict `unit_run_name`'s
    /// `exists` closure has to see.
    struct FrozenClock;
    impl afkd_engine::logclock::LogClock for FrozenClock {
        fn now_local(&self) -> afkd_engine::logclock::StampTime {
            afkd_engine::logclock::StampTime {
                year: 2026,
                month: 7,
                day: 22,
                hour: 14,
                minute: 18,
                second: 2,
                millis: 407,
            }
        }
    }

    /// The vendor seam over the pure `run_name` grammar (ADR-0050 §5): `unit_run_name`
    /// mints the unit name off the clock **and** hands `run_name` a real filesystem
    /// `exists` predicate rooted at `scratch_root`. The grammar itself is pinned in
    /// `engine::runname`; what is only provable here is that the predicate stats the
    /// scratch root, so a second attempt in the same second cannot collide with the
    /// first attempt's directory.
    #[test]
    fn unit_run_name_mints_the_unit_grammar_and_steps_past_a_same_second_collision() {
        let scratch = tempfile::TempDir::new().unwrap();
        let clock = FrozenClock;

        let first = unit_run_name(&clock, scratch.path(), "issue", "42".into(), 1);
        assert_eq!(first, "260722-141802-issue-42-1");

        // The trigger mints the dir it just named; a retry at the *same* instant must not
        // be handed that name back.
        std::fs::create_dir_all(scratch.path().join(&first)).unwrap();
        let second = unit_run_name(&clock, scratch.path(), "issue", "42".into(), 1);
        assert_eq!(
            second, "260722-141802-407-issue-42-1",
            "a same-second collision inserts the millisecond before the kind suffix"
        );
        assert!(
            !scratch.path().join(&second).exists(),
            "the stepped-past name is unused"
        );

        // A different id/attempt is a different natural name, so it never sees the
        // conflict rule — the predicate is keyed on the whole candidate, not the second.
        assert_eq!(
            unit_run_name(&clock, scratch.path(), "issue", "42".into(), 2),
            "260722-141802-issue-42-2"
        );
        // An id the vendor hands through verbatim (a Trello short link) keeps its case.
        assert_eq!(
            unit_run_name(&clock, scratch.path(), "card", "FF2iciHV".into(), 1),
            "260722-141802-card-FF2iciHV-1"
        );
    }

    fn item(author: &str, body: &str) -> FeedbackItem {
        FeedbackItem {
            author: author.to_string(),
            body: body.to_string(),
        }
    }

    /// An empty delta renders nothing at all — not a bare heading — so a brief
    /// claimed mid-race stays byte-identical to its pre-attribution shape.
    #[test]
    fn an_empty_delta_renders_no_section() {
        assert_eq!(render_feedback_section("New feedback", &[]), "");
    }

    /// Two speakers in a disagreeing thread: each line is attributed, and the slice
    /// order (oldest-first, as the vendors sort it) is the rendered order.
    #[test]
    fn two_commenters_each_get_their_own_attributed_line() {
        let s = render_feedback_section(
            "New feedback",
            &[
                item("alice", "this breaks the retry path when the token expires"),
                item(
                    "bob",
                    "disagree, the retry path already handles that — see #412",
                ),
            ],
        );
        assert_eq!(
            s,
            "\n\n## New feedback\n\
             \n**alice:** this breaks the retry path when the token expires\n\
             \n**bob:** disagree, the retry path already handles that — see #412\n"
        );
    }

    /// The inputs that actually break a formatter: a multi-line body (whose interior
    /// newlines must survive), trailing whitespace (normalized to exactly one blank
    /// line between paragraphs), wide CJK + emoji, a body that itself contains `**`
    /// so the prefix is not confusable with the body's own markup, and an author
    /// whose handle is not ASCII.
    #[test]
    fn adversarial_bodies_keep_their_shape_and_gain_only_the_prefix() {
        let s = render_feedback_section(
            "New comments",
            &[
                item(
                    "alice",
                    "first line\nsecond line\n\nthird after a gap   \n\n\n",
                ),
                item(
                    "陳大文",
                    "看起来不对 🚨 — the **bold** claim in §2 is wrong",
                ),
                item("bob", ""),
            ],
        );
        assert_eq!(
            s,
            "\n\n## New comments\n\
             \n**alice:** first line\nsecond line\n\nthird after a gap\n\
             \n**陳大文:** 看起来不对 🚨 — the **bold** claim in §2 is wrong\n\
             \n**bob:** \n"
        );
        // The interior blank line is the body's own; it is not swallowed.
        assert!(s.contains("second line\n\nthird after a gap"), "{s}");
    }

    use afkd_engine::log::{LogSink, LogStream};
    use afkd_engine::logclock::EpochLogClock;
    // The tee's *primary* branch: its records go unread here on purpose — the file
    // branch is the leg under test, and a recording sink keeps the lines off the real
    // stdout the way the retired local `NullSink` did.
    use afkd_engine::testutil::RecordingSink;
    use afkd_engine::trace::{NodeKind, NodeStatus, TraceHandle};

    /// The vendor-seam guard (ADR-0068): [`RunFileLog::open`] wired with **both** a
    /// [`RunFileTee`] and a [`JsonlTraceSink`] over one attempt dir opens `run.log` eagerly
    /// and arms `trace.jsonl` lazily; a node emitted through a [`TraceHandle`] over the same
    /// sink lands in `trace.jsonl`, and — the point of the guard — a `Drop` clears **both**,
    /// so a line written / a node emitted after the fire ends reaches neither file. This is
    /// the trace sibling of the `run.log` arming the keyless [`ServiceRunner`] path already
    /// had; it is what makes a vendor `CallerPrepared` (card-board) run persist a trace.
    #[test]
    fn open_arms_both_run_log_and_trace_then_clears_on_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        // The vendor trigger has already minted the attempt's run dir; `open` writes inside it.
        let name = "260717-114749-card-abc-1";
        std::fs::create_dir_all(dir.path().join(name)).unwrap();
        let run_log_path = dir.path().join(name).join(RUN_LOG_FILE);
        let trace_path = dir.path().join(name).join(TRACE_FILE);

        let clock: Arc<dyn afkd_engine::logclock::LogClock> = Arc::new(EpochLogClock);
        let tee = Arc::new(RunFileTee::new(Arc::clone(&clock), RecordingSink::shared()));
        let sink = Arc::new(JsonlTraceSink::new());
        // A handle over the SAME sink, exactly as the composition root stamps onto every
        // fire's context — the only thing that reaches the armed file.
        let handle = TraceHandle::new(
            Arc::clone(&sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "svc",
            clock,
        );

        {
            let _guard = RunFileLog::open(Some(&tee), Some(&sink), dir.path(), name);
            // `run.log` opens eagerly; `trace.jsonl` is armed but not yet on disk (lazy).
            assert!(run_log_path.exists(), "run.log opens eagerly");
            assert!(
                !trace_path.exists(),
                "trace.jsonl is lazy — no node emitted yet"
            );

            // A nested-workflow shape: a Workflow node with a Cmd child under it.
            let outer = handle.opened(None, NodeKind::Workflow, "task".into(), String::new());
            let inner = handle.opened(
                Some(outer),
                NodeKind::Workflow,
                "implement".into(),
                String::new(),
            );
            let leaf = handle.opened(
                Some(inner),
                NodeKind::Cmd,
                "cargo build".into(),
                String::new(),
            );
            handle.closed(leaf, NodeStatus::Ok, 0, None, None, None, None);
            tee.write_line(LogStream::Stdout, b"a run.log line");
        }

        // After the guard drops, both files hold what the fire wrote and no more.
        let trace = std::fs::read_to_string(&trace_path).unwrap();
        assert!(trace.contains("\"kind\":\"workflow\""), "{trace}");
        assert!(trace.contains("\"kind\":\"cmd\""), "{trace}");
        // The nested shape: the inner workflow parents onto the outer, the cmd onto the inner.
        assert!(
            trace.contains("\"parent\":null") && trace.contains("\"kind\":\"cmd\""),
            "trace holds the full workflow → sub-workflow → cmd tree: {trace}"
        );
        let run_log = std::fs::read_to_string(&run_log_path).unwrap();
        assert!(run_log.contains("a run.log line"), "{run_log}");

        // The clear is the point: post-drop the sinks are Idle, so a further node / line
        // reaches neither file (the tee cleared, the trace sink back to Idle).
        handle.opened(None, NodeKind::Cmd, "after".into(), String::new());
        tee.write_line(LogStream::Stdout, b"after-drop line");
        assert_eq!(
            std::fs::read_to_string(&trace_path).unwrap(),
            trace,
            "trace cleared on drop"
        );
        assert_eq!(
            std::fs::read_to_string(&run_log_path).unwrap(),
            run_log,
            "run.log cleared on drop"
        );
    }

    /// The `trace: None` arm (the `validate`/`doctor` build, which never fires) arms nothing:
    /// `open` with a `run.log` tee but no trace sink leaves the passed-in sink Idle, so a node
    /// emitted through a handle over it writes no `trace.jsonl` — the parity of the `run_log:
    /// None` no-op the tee leg already had.
    #[test]
    fn open_with_no_trace_sink_arms_no_trace_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let name = "260717-114749-card-abc-1";
        std::fs::create_dir_all(dir.path().join(name)).unwrap();

        let clock: Arc<dyn afkd_engine::logclock::LogClock> = Arc::new(EpochLogClock);
        let tee = Arc::new(RunFileTee::new(Arc::clone(&clock), RecordingSink::shared()));
        let sink = Arc::new(JsonlTraceSink::new());
        let handle = TraceHandle::new(
            Arc::clone(&sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "svc",
            clock,
        );

        let _guard = RunFileLog::open(Some(&tee), None, dir.path(), name);
        handle.opened(None, NodeKind::Cmd, "x".into(), String::new());
        assert!(
            !dir.path().join(name).join(TRACE_FILE).exists(),
            "no trace sink wired — nothing armed"
        );
    }
}
