//! afkd's interactive dashboard (`afkd-tui`, ADR-0024): a **pure view-model
//! and layout core** plus a thin **effectful terminal shell**.
//!
//! The crate is a backend-layer leaf in the one-way dependency DAG —
//! `afkd-tui → {afkd-engine, afkd-lang, ratatui}`. Nothing in
//! engine/system/lang/sandbox depends on it; only `afkd-app` does (the attach
//! wiring). The split is strict:
//!
//! - **Pure core** — [`model`], [`layout`],
//!   [`event`] — has **zero** TTY and **zero** `ratatui` dependency. Timestamps
//!   arrive as data (the shell owns the clock), so the whole core is a deterministic
//!   fold + a neutral list-view value, unit-tested without a terminal. [`layout`]
//!   produces a framework-agnostic [`ListView`](layout::ListView); the shell maps it
//!   to `ratatui` widgets (ADR-0025).
//! - **Effectful shell** — [`shell`] — is the lone module that touches `ratatui`, and
//!   through it `crossterm`: raw mode (RAII-restored on drop and panic), the `ratatui`
//!   redraw, and keypress → [`Control`].
//!
//! The crate consumes the engine's [`afkd_engine::report::Reporter`] vocabulary
//! and defines no parallel one: the attached observer ([`ChannelReporter`])
//! transcribes each engine call to a [`ServiceEvent`] on an `mpsc` channel the
//! shell drains on the main thread.
//!
//! **Presentation style.** Every render surface here (list/log/tree/info/footer/help)
//! obeys one style contract — casing, key-hint rendering, terminology, duration/number
//! formatting, glyph/color vocabulary, layout separators, footer/legend parity. The
//! single "one thing to read" is [`docs/tui-style.md`](../../../docs/tui-style.md); its
//! rules are enforced by the colocated drift guards (`legend::assert_canonical_key_glyphs`,
//! `legend::assert_title_case_labels`), so drift fails a unit test, not review.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod event;
pub(crate) mod family;
pub mod help;
pub mod infoview;
pub mod keys;
pub mod layout;
pub mod legend;
pub mod logring;
pub(crate) mod logsink;
pub(crate) mod logview;
pub mod model;
pub mod notice;
pub mod palette;
pub mod ring;
pub mod scrollbar;
pub mod shell;
pub mod tracetree;
pub mod treeview;

use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use afkd_engine::report::Reporter;

pub use event::{ChannelReporter, ServiceEvent, ServiceSpec};
pub use family::FamilyCount;
pub use infoview::InfoView;
pub use keys::Keys;
pub use layout::{list_view, ListView, Row};
pub use logring::{LogRing, LogSeam, LOG_RING_CAPACITY};
pub use logsink::{ChannelLogSink, LogLine};
pub use model::{
    config_order_rank, Badge, CardModel, ConfirmVerb, DashboardModel, Filter, HostLoad, Pane,
    PendingConfirm, RunState, UiIntent, UiState, ViewMode, ViewState,
};
pub use notice::{Ack, Notice, Refusal, Verb};
pub use palette::Palette;
pub use scrollbar::Scrollbar;
pub use shell::{quitting_refuses, Control, KeyContext, Shell};
pub use tracetree::{TraceTree, TRACE_TREE_CAPACITY};
pub use treeview::{render_offline, Connector, Guide, TreeRow};

/// Build the dashboard observer and its event channel: the `Arc<dyn Reporter>` the
/// app attaches to the [`Supervisor`](afkd_engine::supervisor::Supervisor) (via
/// `with_reporter`) and the [`Receiver`] the shell's tick loop drains on the main
/// thread. Service threads only ever *send*; the render loop only ever *reads* — no
/// shared mutable model crosses threads.
pub fn observer() -> (Arc<dyn Reporter>, Receiver<ServiceEvent>) {
    let (tx, rx) = mpsc::channel();
    (Arc::new(ChannelReporter::new(tx)), rx)
}

/// How many captured log lines the bounded log channel buffers before back-pressure
/// would set in (ADR-0027). The channel is **best-effort**: rather than ever block a
/// service run, a sink whose lines outrun the shell's per-tick drain drops the
/// overflow (the scrollback shows a gap, never a stall). `4096` is generous enough
/// that a normal burst between two ~100 ms ticks is never lost, while bounding the
/// in-flight memory a runaway service can pin.
pub(crate) const LOG_CHANNEL_CAPACITY: usize = 4096;

/// Build the log-capture channel and a per-service sink factory (ADR-0027): the
/// [`Receiver`] the shell's tick loop drains into each service's
/// [`LogRing`](crate::logring::LogRing), plus a `sink_for(name)` closure the app calls
/// once per service to mint that service's [`ChannelLogSink`] (an
/// `Arc<dyn LogSink>`) — the **separate** channel from [`observer`]'s `ServiceEvent`
/// stream. Every sink shares the one [`SyncSender`](std::sync::mpsc::SyncSender); the
/// render loop only ever reads. The channel is **bounded** ([`LOG_CHANNEL_CAPACITY`])
/// and best-effort: a full/closed channel drops the line via `try_send`, never blocking
/// a run.
/// The concrete civil-time [`LogClock`](afkd_engine::logclock::LogClock) is injected
/// from `app` (which owns the `system` adapter), keeping `tui` free of any OS/`system`
/// dependency: each minted [`ChannelLogSink`] reads it once per captured physical line
/// to stamp the structured [`StampTime`](afkd_engine::logclock::StampTime) the pure log
/// view renders as a time-only stamp and derives day markers from (ADR-0042).
pub fn log_channel(
    clock: Arc<dyn afkd_engine::logclock::LogClock>,
) -> (
    impl Fn(&str) -> Arc<dyn afkd_engine::log::LogSink>,
    Receiver<LogLine>,
) {
    let (tx, rx) = mpsc::sync_channel::<LogLine>(LOG_CHANNEL_CAPACITY);
    let sink_for = move |service: &str| -> Arc<dyn afkd_engine::log::LogSink> {
        Arc::new(ChannelLogSink::new(service, tx.clone(), Arc::clone(&clock)))
    };
    (sink_for, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::log::LogStream;
    use afkd_engine::logclock::{LogClock, StampTime};

    /// A fixed-instant clock so a captured line's `stamp` is deterministic.
    struct FixedClock(StampTime);
    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }

    fn fixed() -> StampTime {
        StampTime {
            year: 2026,
            month: 6,
            day: 26,
            hour: 17,
            minute: 42,
            second: 9,
            millis: 123,
        }
    }

    #[test]
    fn observer_transcribes_a_reporter_call_to_a_service_event() {
        let (reporter, rx) = observer();
        reporter.run_started("svc");
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            vec![ServiceEvent::RunStarted {
                service: "svc".into()
            }],
        );
    }

    #[test]
    fn log_channel_sink_tags_lines_with_their_service_and_stamp() {
        // The injected clock stamps each captured line, and the stored text is date-free
        // (no `StampingSink` wrap on this path) — the structured `StampTime` carries the
        // civil time instead (ADR-0042).
        let (sink_for, rx) = log_channel(Arc::new(FixedClock(fixed())));
        let sink = sink_for("svc");
        sink.write_line(LogStream::Stdout, b"[svc] hello\n");
        let got: Vec<LogLine> = rx.try_iter().collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].service, "svc");
        assert_eq!(got[0].line, "[svc] hello");
        assert_eq!(got[0].stamp, fixed());
    }

    #[test]
    fn the_log_capacity_constants_are_exported_and_positive() {
        // Assert the re-exported capacities compile and carry sane values (a const
        // block so the compile-time check is not flagged as a constant assertion).
        const _: () = assert!(LOG_CHANNEL_CAPACITY > 0);
        const _: () = assert!(LOG_RING_CAPACITY > 0);
    }
}
