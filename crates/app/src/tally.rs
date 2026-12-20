//! The file-backed run tally: each service's run counts and the time its last run ended,
//! persisted to `tally.json` so a restarted daemon still knows them. A service that keeps only
//! its failures cannot recover them from its run dirs, so the daemon records every completed run
//! here, whatever the service's `keep_runs`, and seeds the boot from the file once. The daemon
//! only adds to it: a service the config no longer names keeps its entry, so one that comes back
//! goes on from its old count.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

use afkd_engine::sync::lock;
use afkd_wire::backfill::RunTally;

/// A file-backed tally of each service's completed runs, by registry name.
#[derive(Debug)]
pub(crate) struct FileRunTally {
    /// The `tally.json` the map is written to.
    path: PathBuf,
    /// Registry name → its tally. Held across the write of the file, so concurrent records
    /// reach it in order and none is lost.
    tallies: Mutex<BTreeMap<String, RunTally>>,
}

impl FileRunTally {
    /// Loads the tally at `path`. A missing or garbled file is an empty tally, never a fault.
    /// It writes nothing and prunes nothing, so a service the config no longer names keeps its
    /// entry.
    pub(crate) fn load(path: PathBuf) -> Self {
        let tallies = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            tallies: Mutex::new(tallies),
        }
    }

    /// The tally as it stands, for the boot seeds.
    #[must_use]
    pub(crate) fn snapshot(&self) -> HashMap<String, RunTally> {
        lock(&self.tallies)
            .iter()
            .map(|(name, tally)| (name.clone(), *tally))
            .collect()
    }

    /// Counts one completed run of `service` and stamps its end as now, then writes the whole
    /// map atomically and best-effort, pretty for an operator's `cat`. The lock is held across
    /// the write, so concurrent records reach the file in order.
    pub(crate) fn record(&self, service: &str, failed: bool, elapsed_ms: u64) {
        let mut tallies = lock(&self.tallies);
        let tally = tallies.entry(service.to_owned()).or_default();
        tally.history.add_run(failed, elapsed_ms);
        tally.last_activity_ms = afkd_wire::status::now_ms();
        crate::atomic::write_pretty_json(&self.path, &*tallies);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_adds_to_the_entry_a_previous_daemon_left() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tally.json");
        std::fs::write(
            &path,
            r#"{
              "lunchbox.flaky": {
                "runs_total": 3, "run_failures_total": 1,
                "run_time_total_ms": 3000, "ok_run_time_total_ms": 2000,
                "last_activity_ms": 5
              },
              "retired.7": {
                "runs_total": 9, "run_failures_total": 0,
                "run_time_total_ms": 90, "ok_run_time_total_ms": 90,
                "last_activity_ms": 7
              }
            }"#,
        )
        .expect("write tally");
        let retired = FileRunTally::load(path.clone()).snapshot()["retired.7"];

        let before = afkd_wire::status::now_ms();
        FileRunTally::load(path.clone()).record("lunchbox.flaky", true, 250);

        let after = FileRunTally::load(path).snapshot();
        let flaky = after["lunchbox.flaky"];
        assert_eq!(flaky.history.runs_total, 4);
        assert_eq!(flaky.history.run_failures_total, 2);
        assert_eq!(flaky.history.run_time_total_ms, 3_250);
        assert_eq!(flaky.history.ok_run_time_total_ms, 2_000);
        assert!(
            (before..=afkd_wire::status::now_ms()).contains(&flaky.last_activity_ms),
            "{flaky:?}"
        );
        assert_eq!(
            after["retired.7"], retired,
            "an entry the record did not name"
        );
    }

    #[test]
    fn a_missing_or_garbled_tally_is_empty_and_creates_no_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cut_short = r#"{"デプロイ": {"runs_total": 3, "run_fail"#;
        let wrong_typed = r#"{"reports.1": {"runs_total": "three"}}"#;
        let not_an_object = "[1, 2, 3]";
        for (file, content) in [
            ("cut-short.json", Some(cut_short)),
            ("wrong-typed.json", Some(wrong_typed)),
            ("not-an-object.json", Some(not_an_object)),
            ("absent.json", None),
        ] {
            let path = dir.path().join(file);
            if let Some(content) = content {
                std::fs::write(&path, content).expect("write garbled tally");
            }
            let tally = FileRunTally::load(path.clone());
            assert!(tally.snapshot().is_empty(), "{file}");
            assert_eq!(
                std::fs::read_to_string(&path).ok().as_deref(),
                content,
                "{file}: a load writes nothing"
            );
        }
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("read dir").count(),
            3,
            "no file was created for the absent path"
        );
    }
}
