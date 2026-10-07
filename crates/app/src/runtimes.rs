//! The daemon's [`RunTimes`]: where a graceful quit reads how long each service
//! typically runs (ADR-0026's 2026-10-07 amendment), from what the daemon already has.
//!
//! Nothing new is stored. The recorded half is the run corpus `afkd runs` lists — the
//! same [`run_listing`] over the same `<state dir>/runs/<segment>` dirs — and the
//! in-memory half is the last run time the status model already folds for `afkd status`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use afkd_config::name_segment;
use afkd_engine::quit::RunTimes;

use crate::backfill::run_listing;
use crate::headless::HeadlessReporter;

/// The [`RunTimes`] a headless daemon hands its supervisor.
pub(crate) struct DaemonRunTimes {
    /// The run corpus base, `<state dir>/runs` — `None` when the home could not be
    /// resolved, which leaves only the in-memory times.
    runs_base: Option<PathBuf>,
    /// The reporter whose status model holds each service's last run.
    reporter: Arc<HeadlessReporter>,
}

impl DaemonRunTimes {
    /// Read recorded runs under `runs_base` and last runs off `reporter`'s status model.
    pub(crate) fn new(runs_base: Option<PathBuf>, reporter: Arc<HeadlessReporter>) -> Self {
        Self {
            runs_base,
            reporter,
        }
    }
}

impl RunTimes for DaemonRunTimes {
    /// The elapsed times of the finished runs among `service`'s newest `n` run dirs,
    /// newest first: exactly the rows `afkd runs` prints with a time. A run still in
    /// flight, or one a killed daemon left unclosed, has no time and is skipped.
    fn recorded(&self, service: &str, n: usize) -> Vec<Duration> {
        let Some(base) = &self.runs_base else {
            return Vec::new();
        };
        run_listing(&base.join(name_segment(service)), n)
            .into_iter()
            .filter_map(|entry| entry.verdict)
            .map(|(_, elapsed_ms)| Duration::from_millis(elapsed_ms))
            .collect()
    }

    fn last(&self, service: &str) -> Option<Duration> {
        self.reporter.last_run(service)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_engine::log::JsonlTraceSink;
    use afkd_engine::logclock::StampTime;
    use afkd_engine::report::Reporter;
    use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent, TraceNode, TraceSink};
    use afkd_system::SignalListener;

    use crate::daemonlog::DaemonLog;
    use crate::headless::InterruptInbox;
    use crate::status::StatusHandle;
    use crate::tracefile::TRACE_FILE;

    /// Plant one run dir under `runs/<segment>/<run>` holding a single `cmd` root that closed
    /// after `elapsed_ms` — or never closed, a run still in flight — through the real writer.
    fn plant_run(runs: &std::path::Path, segment: &str, run: &str, elapsed_ms: Option<u64>) {
        let dir = runs.join(segment).join(run);
        std::fs::create_dir_all(&dir).expect("mkdir run");
        let sink = JsonlTraceSink::new();
        let target = dir.join(TRACE_FILE);
        sink.install(Box::new(move || {
            std::fs::File::create(&target)
                .ok()
                .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
        }));
        sink.emit(TraceEvent::Opened {
            node: TraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Cmd,
                label: "cargo build --release # 日本語 ✓".into(),
                detail: String::new(),
            },
            at: StampTime {
                year: 2026,
                month: 10,
                day: 7,
                hour: 10,
                minute: 33,
                second: 0,
                millis: 0,
            },
        });
        if let Some(elapsed_ms) = elapsed_ms {
            sink.emit(TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Ok,
                elapsed_ms,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            });
        }
        sink.clear();
    }

    #[test]
    fn recorded_reads_the_run_corpus_and_last_reads_the_status_model() {
        let home = tempfile::tempdir().expect("tempdir");
        let runs = home.path().join("runs");
        // A namespaced pool copy: its run dir is the `name_segment` spelling.
        plant_run(
            &runs,
            "selfdev.develop.1",
            "261007-103300-a",
            Some(3_600_000),
        );
        plant_run(
            &runs,
            "selfdev.develop.1",
            "261007-113300-b",
            Some(4_200_000),
        );
        plant_run(&runs, "selfdev.develop.1", "261007-123300-c", None);

        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::new(DaemonLog::disabled()),
        ));
        let names = vec!["claude::brownout".to_string()];
        reporter.set_status(Arc::new(StatusHandle::new(
            home.path().join("status.json"),
            &home.path().join("daemon.afkd"),
            &names,
        )));
        let times = DaemonRunTimes::new(Some(runs), Arc::clone(&reporter));

        let mut recorded = times.recorded("selfdev::develop.1", 10);
        recorded.sort();
        assert_eq!(
            recorded,
            [Duration::from_secs(3600), Duration::from_secs(4200)],
            "finished runs only: the one in flight has no time",
        );
        assert!(times.recorded("never::ran", 10).is_empty());

        assert_eq!(times.last("claude::brownout"), None, "not run yet");
        reporter.run_ok("claude::brownout", Duration::from_secs(36));
        assert_eq!(
            times.last("claude::brownout"),
            Some(Duration::from_secs(36))
        );

        let homeless = DaemonRunTimes::new(None, reporter);
        assert!(homeless.recorded("selfdev::develop.1", 10).is_empty());
    }
}
