//! afkd's interactive dashboard: a pure view-model and layout core ([`model`], [`layout`],
//! [`event`]), with no TTY and no `ratatui`, plus [`shell`], the one module that touches
//! the terminal. Each engine report call arrives as one [`ServiceEvent`], folded on the
//! main thread.
//!
//! Every render surface follows [`docs/tui-style.md`](../../../docs/tui-style.md), enforced
//! by the drift guards in [`legend`].

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
#![allow(
    clippy::assert_is_empty,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::cast_lossless,
    clippy::default_trait_access,
    clippy::duration_suboptimal_units,
    clippy::elidable_lifetime_names,
    clippy::items_after_statements,
    clippy::manual_string_new,
    clippy::many_single_char_names,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::match_wildcard_for_single_variants,
    clippy::maybe_infinite_iter,
    clippy::needless_pass_by_value,
    clippy::nonminimal_bool,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::similar_names,
    clippy::single_match_else,
    clippy::struct_excessive_bools,
    clippy::unchecked_time_subtraction,
    clippy::uninlined_format_args,
    clippy::unnested_or_patterns,
    reason = "cleared by the next change"
)]

use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

pub use event::{ServiceEvent, ServiceSpec};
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

/// How many captured log lines the log channel buffers. Best-effort: a sink that outruns
/// the shell's per-tick drain drops the overflow rather than ever block a run, and the cap
/// bounds what a runaway service can pin.
pub(crate) const LOG_CHANNEL_CAPACITY: usize = 4096;

/// Builds the log-capture channel: the [`Receiver`] the shell drains into each service's
/// [`LogRing`], and a `sink_for(name)` closure minting each
/// service's [`ChannelLogSink`]. A full or closed channel drops the line, never blocking a
/// run. The clock is injected so `tui` stays free of any OS dependency.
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
}
