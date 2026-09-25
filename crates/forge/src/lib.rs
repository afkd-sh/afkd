//! afkd **forge base layer**: the vendor-blind drive the gitea/github/gitlab
//! trigger providers share.
//!
//! Each forge vendor crate is a structural sibling (a `client.rs` HTTP seam, a
//! `common.rs` claim helper, `settings.rs`, and two triggers). Six slices of that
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
//!   ([`render_feedback_section`]), the fixed scratch/run filenames
//!   ([`RUN_LOG_FILE`], [`TRACE_FILE`], [`TASK_FILE`], [`ISSUE_DIR`], [`NUMBER_FILE`]),
//!   and the untrusted-text frame the spine writes [`TASK_FILE`] under ([`brief`]);
//! - the **HTTP spine** off `client.rs` ([`http`]): the shared pooled agent (one
//!   per timeout config, process-wide, with its own idle/age expiry),
//!   absolute-URL construction off an already-resolved API root, auth-header
//!   stamping, the send-and-decode path, the JSON extraction helpers and the
//!   status/transport/decode error mapping — plus path-segment percent-encoding
//!   and the shared timestamp reader ([`rfc3339`]);
//! - the **PR/issue data vocabulary** ([`units`]) — the repo coordinate, the user,
//!   the issue, the pull request, the comment and the review a trigger's units are
//!   made of — and the pure decisions over it ([`feedback`]): the watermark, the
//!   feedback delta, and the brief they render into. Each vendor decodes its own
//!   JSON *into* these types, so the eligibility rule cannot drift between two
//!   forges whose APIs are the same shape.
//! - the **claim decision** ([`claim`]): the marker text, the marker predicate and
//!   the winner rule — a marker written into the unit's append-only comment log, a
//!   settle, a re-read, and a winner picked by a *pure function of that shared list*,
//!   so two racing instances compute the same answer. Generic in the vendor's
//!   comment-id type, since a forge's ids are numeric where Trello's are opaque
//!   strings and a lexical compare of numbers would order them wrongly.
//! - the **lifecycle-action vocabulary** and its parser ([`lifecycle`]): the six
//!   actions an `on_claim`/`on_done`/`on_fail` block is written in, the flatten of
//!   such a block into an ordered [`LifecycleAction`](lifecycle::LifecycleAction)
//!   list, and the `@{run:…}` legality check a `comment` carries (ADR-0064) — one
//!   key table and one set of faults, so a change to the run-fact vocabulary lands
//!   once instead of in three `settings.rs` files. Only the vocabulary: which
//!   moments exist and which of them receive the run's facts stays with the vendor
//!   (gitea and trello have a fourth, `on_park`), as does the dispatch below.
//!
//! This is the *base*, not the variant. What stays per-vendor is what genuinely
//! diverges: the eligibility rule and the target iteration (one repo, an org's
//! repos, a project), how a win is *shown* on the unit once the shared decision
//! above has been made — the credential vocabulary, the assignee/label/state
//! strategies, and the lifecycle-action *dispatch*, which performs the parsed
//! actions (Gitea's replace-set assignee vs GitHub's additive add/remove vs
//! GitLab's id-set, by-id vs by-name label removal, the login vs user-record
//! identity) — and the brief.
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
use std::sync::Arc;

use afkd_engine::log::{JsonlTraceSink, RunFileTee};
use afkd_engine::logclock::LogClock;
use afkd_engine::runname::{run_name, RunKind};

pub mod brief;
pub mod claim;
pub mod drive;
pub mod feedback;
pub mod http;
pub mod lifecycle;
pub mod rfc3339;
pub mod units;
pub mod watch;

pub use drive::{ClaimFault, Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};
pub use feedback::{render_feedback_section, FeedbackItem};

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `run_agent` step's `prompt_file` override referencing it by its
/// literal path).
///
/// The spine writes this one entry under [`brief::framed`] — a header naming the item's
/// source and marking everything below it as data, since its contents are a third
/// party's text (ADR-0081).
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

/// Scratch-root-relative marker file an agent writes (via its vendor skill's `ask`
/// action) to request the run be **parked** pending human input. The workflow gates
/// on it to stop the run at the ask — `if run_cmd "test -f $AFKD_SCRATCH_DIR/park"
/// { fail … }` — and the vendor's `classify` then reads it to park the unit rather
/// than fail it, re-claiming once a human replies.
///
/// It lives in the attempt's scratch dir, which the agent reaches through
/// [`afkd_engine::context::ENV_SCRATCH_DIR`], for two reasons. The scratch dir is
/// *outside* any `in_worktree` copy, so agent, gate, and trigger name the same file
/// whether the run is in-repo or in a worktree the engine tears down. And it is
/// minted fresh per unit-attempt, so a marker can only ever speak for the attempt
/// that wrote it — there is no stale marker to park the next unit, and no cleanup
/// step to forget.
pub const PARK_FILE: &str = "park";

/// The scratch sub-location holding the bare issue number/iid (issue trigger), so
/// the bundled skills can find which issue a run belongs to.
pub const ISSUE_DIR: &str = "issue";

/// The file under the issue/PR/MR scratch sub-location holding the bare number.
pub const NUMBER_FILE: &str = "number";

// The poison-recovering lock helper is owned by `afkd_engine::sync`; re-exported
// here because it is the vendor layer's single import surface — the triggers' test
// doubles reach it as `afkd_forge::lock` (trello) or `crate::common::lock` (the
// three forge vendors) to serialize their scripted state.
pub use afkd_engine::sync::lock;

/// Mint the per-attempt run name for a unit-driven fire (ADR-0050 §5): the
/// `<yymmdd>-<hhmmss>-<kind>-<id>-<attempt>` grammar off `clock`, with the same-second
/// conflict rule stat-ing candidate dirs under `scratch_root`. `id` is the bare
/// issue/pr number (already filesystem-safe); `kind` is the trigger's run-name word
/// ([`ForgeUnits::run_kind`]).
pub fn unit_run_name(
    clock: &dyn LogClock,
    scratch_root: &Path,
    kind: &str,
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
