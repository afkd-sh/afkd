//! The per-home status snapshot: a running daemon folds its reporter events into a small
//! per-service model and writes it atomically to `status.json` on each event, which
//! `afkd status` renders through [`afkd_wire::status`]. Times are epoch milliseconds, so the
//! reader computes relative ages with no zone handling. Best-effort: a status-file fault never
//! disturbs the run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use afkd_engine::queue::waiting_for;
use afkd_engine::sync::lock;
use afkd_wire::cloud::CloudStatus;
use afkd_wire::status::now_ms;

/// The last completed run of a service, for the status view.
#[derive(Debug, Clone)]
struct LastRun {
    /// When the run finished (epoch ms).
    at_ms: u64,
    /// `"ok"` or `"failed"`.
    outcome: &'static str,
    /// The engine-measured run duration, in milliseconds.
    duration_ms: u64,
}

/// One service's folded runtime state.
#[derive(Debug, Clone, Default)]
struct ServiceState {
    /// The lifecycle state, from `starting` to `crashed`.
    state: String,
    /// Completed (successful) runs.
    runs: u64,
    /// Faulted runs.
    failures: u64,
    /// afkd-side, non-run diagnostics.
    errors: u64,
    /// The last step entered in the current run, cleared at run end.
    breadcrumb: Option<String>,
    /// The most recent fault or crash reason.
    last_error: Option<String>,
    /// The last completed run.
    last_run: Option<LastRun>,
    /// Cumulative agent usage folded from `agent_finished`.
    tokens: u64,
    turns: u64,
    cost: f64,
    /// Cumulative wall time of completed runs; the reader adds a live run's tail.
    busy_ms: u64,
    /// The start stamp of an in-flight run, `None` when idle.
    run_started_ms: Option<u64>,
}

/// The folded, serializable status of a running daemon.
#[derive(Debug)]
struct StatusModel {
    pid: u32,
    config_path: String,
    started_ms: u64,
    updated_ms: u64,
    /// When the daemon exited cleanly, `None` while running, so the surviving file reads as
    /// gone. A crash writes nothing, and the lock cross-check is the backstop.
    exited_ms: Option<u64>,
    /// Why the daemon exited (`"graceful"` / `"forced"`), `None` while running.
    exit_reason: Option<String>,
    /// Per-service state, name-ordered so the output is stable.
    services: BTreeMap<String, ServiceState>,
    /// A joined daemon's link and what it runs, `None` on a machine running its own files.
    cloud: Option<CloudStatus>,
}

/// The state a parked service reads as on `afkd status` and the `afkd top` seed. Boot seeds
/// every service `starting` and lets the parked ones settle; a reload-added service, which a
/// hot reload never arms, has no such edge, so it is seeded here directly.
pub(crate) const PARKED_STATE: &str = "stopped";

impl StatusModel {
    fn new(pid: u32, config_path: &Path, service_names: &[String]) -> Self {
        let now = now_ms();
        let services = service_names
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    ServiceState {
                        state: "starting".to_owned(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        Self {
            pid,
            config_path: config_path.display().to_string(),
            started_ms: now,
            updated_ms: now,
            exited_ms: None,
            exit_reason: None,
            services,
            cloud: None,
        }
    }

    /// Mutates the named service's state, creating it if a reload added it after seed.
    fn service_mut(&mut self, name: &str) -> &mut ServiceState {
        self.services.entry(name.to_owned()).or_default()
    }

    /// The status document as a value, the one place its shape is spelled, so the file and
    /// the wire cannot describe a daemon differently.
    fn to_value(&self) -> serde_json::Value {
        let services: Vec<serde_json::Value> = self
            .services
            .iter()
            .map(|(name, s)| {
                let last_run = s.last_run.as_ref().map(|lf| {
                    serde_json::json!({
                        "at_ms": lf.at_ms,
                        "outcome": lf.outcome,
                        "duration_ms": lf.duration_ms,
                    })
                });
                serde_json::json!({
                    "name": name,
                    "state": s.state,
                    "runs": s.runs,
                    "failures": s.failures,
                    "errors": s.errors,
                    "breadcrumb": s.breadcrumb,
                    "last_error": s.last_error,
                    "last_run": last_run,
                    "tokens": s.tokens,
                    "turns": s.turns,
                    "cost": s.cost,
                    "busy_ms": s.busy_ms,
                    "run_started_ms": s.run_started_ms,
                })
            })
            .collect();
        let mut value = serde_json::json!({
            "pid": self.pid,
            "config_path": self.config_path,
            "started_ms": self.started_ms,
            "updated_ms": self.updated_ms,
            "exited_ms": self.exited_ms,
            "exit_reason": self.exit_reason,
            "services": services,
        });
        // A machine running its own files has no block at all, so a reader cannot take it for
        // a joined one.
        if let (Some(cloud), Some(document)) = (&self.cloud, value.as_object_mut()) {
            if let Ok(block) = serde_json::to_value(cloud) {
                document.insert("cloud".to_owned(), block);
            }
        }
        value
    }
}

/// A live status handle: the model and the file it writes on each fold.
#[derive(Debug)]
pub(crate) struct StatusHandle {
    path: PathBuf,
    model: Mutex<StatusModel>,
}

impl StatusHandle {
    /// Seeds the snapshot and writes the initial file.
    pub(crate) fn new(path: PathBuf, config_path: &Path, service_names: &[String]) -> Self {
        let handle = Self {
            model: Mutex::new(StatusModel::new(
                std::process::id(),
                config_path,
                service_names,
            )),
            path,
        };
        handle.flush();
        handle
    }

    /// Folds one change into the model, stamps `updated`, and rewrites the file.
    fn update(&self, f: impl FnOnce(&mut StatusModel)) {
        {
            let mut model = lock(&self.model);
            f(&mut model);
            model.updated_ms = now_ms();
        }
        self.flush();
    }

    /// Writes the model to `path` atomically, best-effort.
    fn flush(&self) {
        let value = lock(&self.model).to_value();
        crate::atomic::write_pretty_json(&self.path, &value);
    }

    /// The model as the compact wire document, answering a status query. The caller sends
    /// outside every lock; compact, since it rides one capped frame.
    pub(crate) fn compact_json(&self) -> String {
        lock(&self.model).to_value().to_string()
    }

    /// How long `service`'s last completed run took, or `None` before its first. A graceful
    /// quit orders a service with no run records by it.
    pub(crate) fn last_run_ms(&self, service: &str) -> Option<u64> {
        let model = lock(&self.model);
        model
            .services
            .get(service)?
            .last_run
            .as_ref()
            .map(|run| run.duration_ms)
    }

    /// Says what a joined daemon's link and configuration are, `None` for a daemon running
    /// its own files. The file is rewritten only when the block changed, so a caller may say
    /// it on every wake.
    pub(crate) fn set_cloud(&self, cloud: Option<CloudStatus>) {
        if lock(&self.model).cloud == cloud {
            return;
        }
        self.update(|m| m.cloud = cloud);
    }

    /// The service armed (`init` succeeded, trigger about to poll): now idle.
    pub(crate) fn armed(&self, service: &str) {
        self.update(|m| "idle".clone_into(&mut m.service_mut(service).state));
    }

    /// A run is parked at a lane's door, what it waits for as its breadcrumb: the lane, or the
    /// machine's run limit for a run on no lane. The run clock does not start until the run
    /// does.
    pub(crate) fn queued(&self, service: &str, queue: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            "queued".clone_into(&mut s.state);
            s.breadcrumb = Some(waiting_for(queue));
        });
    }

    /// A poller's beat is asking its vendor for work; the lane breadcrumb goes, and the run
    /// clock still has not started.
    pub(crate) fn checking(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            "checking".clone_into(&mut s.state);
            s.breadcrumb = None;
        });
    }

    /// The check is over: back to idle, but only if still `checking`, since this close lands
    /// after whatever the check started.
    pub(crate) fn check_done(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            if s.state == "checking" {
                "idle".clone_into(&mut s.state);
            }
        });
    }

    /// A run began: mark the service busy and clear any stale step breadcrumb.
    pub(crate) fn run_started(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            "busy".clone_into(&mut s.state);
            s.breadcrumb = None;
            s.run_started_ms = Some(now_ms());
        });
    }

    /// A running run's `with queue(…)` block waits for a place on `queue`: `queued`, the lane
    /// as its breadcrumb. The run clock runs on, since the wait is part of the run. A block
    /// outside a run, in `on_start`, moves nothing.
    pub(crate) fn run_queued(&self, service: &str, queue: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            if s.run_started_ms.is_some() {
                "queued".clone_into(&mut s.state);
                s.breadcrumb = Some(format!("queue {queue}"));
            }
        });
    }

    /// The block's wait is over: back to `busy`, but only if still `queued`, since a stop may
    /// have moved the service on.
    pub(crate) fn run_unqueued(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            if s.state == "queued" {
                "busy".clone_into(&mut s.state);
                s.breadcrumb = None;
            }
        });
    }

    /// A breadcrumb-worthy step was entered inside the current run.
    pub(crate) fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.update(|m| m.service_mut(service).breadcrumb = Some(breadcrumb.to_owned()));
    }

    /// A run finished successfully: count it, record the last run, return to idle.
    pub(crate) fn run_ok(&self, service: &str, duration_ms: u64) {
        self.update(|m| {
            let now = now_ms();
            let s = m.service_mut(service);
            s.runs += 1;
            "idle".clone_into(&mut s.state);
            s.breadcrumb = None;
            s.busy_ms += duration_ms;
            s.run_started_ms = None;
            s.last_run = Some(LastRun {
                at_ms: now,
                outcome: "ok",
                duration_ms,
            });
        });
    }

    /// A run faulted: count it, record the reason and last run, return to idle.
    pub(crate) fn run_failed(&self, service: &str, reason: &str, duration_ms: u64) {
        self.update(|m| {
            let now = now_ms();
            let s = m.service_mut(service);
            s.failures += 1;
            "idle".clone_into(&mut s.state);
            s.breadcrumb = None;
            s.busy_ms += duration_ms;
            s.run_started_ms = None;
            s.last_error = Some(reason.to_owned());
            s.last_run = Some(LastRun {
                at_ms: now,
                outcome: "failed",
                duration_ms,
            });
        });
    }

    /// An agent run finished: accumulate its confirmed turns/tokens/cost.
    pub(crate) fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.turns += u64::from(turns.unwrap_or(0));
            s.tokens += tokens.unwrap_or(0);
            s.cost += cost.unwrap_or(0.0);
        });
    }

    /// An afkd-side, non-run diagnostic.
    pub(crate) fn service_error(&self, service: &str, reason: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.errors += 1;
            s.last_error = Some(reason.to_owned());
        });
    }

    /// The service exited involuntarily (its `init` or its trigger loop faulted): mark it
    /// crashed.
    pub(crate) fn crashed(&self, service: &str, reason: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            "crashed".clone_into(&mut s.state);
            s.last_error = Some(reason.to_owned());
        });
    }

    /// A control pause or resume. The resume edge fires before the re-armed thread runs
    /// `init`, so it means `starting`.
    pub(crate) fn paused(&self, service: &str, paused: bool) {
        self.update(|m| {
            let state = if paused { "stopped" } else { "starting" };
            state.clone_into(&mut m.service_mut(service).state);
        });
    }

    /// A graceful-drain stop is transitioning this running service to stopping.
    pub(crate) fn stopping(&self, service: &str) {
        self.update(|m| "stopping".clone_into(&mut m.service_mut(service).state));
    }

    /// The daemon exited cleanly: stamp the exit, so the file, which outlives the process,
    /// reads as gone rather than frozen live.
    pub(crate) fn mark_exited(&self, reason: &str) {
        self.update(|m| {
            m.exited_ms = Some(now_ms());
            m.exit_reason = Some(reason.to_owned());
        });
    }

    /// A reload added `name`: seed it at [`PARKED_STATE`] so it lists at once. A parked add
    /// emits no reporter event, and a parked service never runs to surface lazily.
    pub(crate) fn seed_service(&self, name: &str) {
        self.update(|m| {
            m.services.insert(
                name.to_owned(),
                ServiceState {
                    state: PARKED_STATE.to_owned(),
                    ..Default::default()
                },
            );
        });
    }

    /// A reload dropped `name`; an orphan keeps its live entry.
    pub(crate) fn remove_service(&self, name: &str) {
        self.update(|m| {
            m.services.remove(name);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::queue::RUN_LIMIT;
    use afkd_wire::cloud::LinkState;
    use afkd_wire::status::render_status;

    #[test]
    fn fold_tracks_runs_failures_and_state() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["s".to_owned()],
        );
        handle.armed("s");
        handle.run_started("s");
        handle.step_entered("s", "in_worktree");
        handle.run_ok("s", 1200);
        handle.run_started("s");
        handle.run_failed("s", "boom", 300);
        handle.agent_finished("s", Some(3), Some(1000), Some(1.25));

        let json = std::fs::read_to_string(&path).expect("status written");
        // Pretty form: ends in a newline, and keys are 2-space indented. The nested
        // `last_run` object below exercises indent depth >1.
        assert!(json.ends_with('\n'), "status.json ends with a newline");
        assert!(
            json.contains("\n  \""),
            "status.json is pretty (2-space-indented keys); json=\n{json}"
        );
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let svc = &v["services"][0];
        assert_eq!(svc["name"], "s");
        assert_eq!(svc["runs"], 1);
        assert_eq!(svc["failures"], 1);
        assert_eq!(svc["state"], "idle");
        assert_eq!(svc["turns"], 3);
        assert_eq!(svc["tokens"], 1000);
        assert_eq!(svc["last_run"]["outcome"], "failed");
        // Cumulative run time is folded (1200 ok + 300 fail); the in-flight stamp is
        // cleared once the run completes.
        assert_eq!(svc["busy_ms"], 1500);
        assert!(svc["run_started_ms"].is_null());
        // ADR-0083 §1.4 renamed the run keys with no alias (ADR-0069): the retired spellings
        // are gone from the document, not written beside the new ones.
        for retired in ["fires", "last_fire", "fire_started_ms"] {
            assert!(
                svc.get(retired).is_none(),
                "the retired `{retired}` key is still written; json=\n{json}"
            );
        }
    }

    /// Reads back the on-disk snapshot and returns the service object named `name`, if any.
    fn read_service(path: &Path, name: &str) -> Option<serde_json::Value> {
        let json = std::fs::read_to_string(path).expect("status written");
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        v["services"]
            .as_array()
            .expect("services array")
            .iter()
            .find(|s| s["name"] == name)
            .cloned()
    }

    #[test]
    fn a_reload_seeds_parked_like_boot_drops_a_removed_entry_and_a_stray_event_creates_one() {
        // A reload-added service is seeded parked (`stopped`) with zero counters, so `afkd
        // status` lists it immediately without a run; its `autostart` does not enter into it,
        // since a hot reload never arms. Parity: it is byte-identical in
        // status.json to a boot-config parked service bar its name — the boot-parked net
        // state modelled by its settling edge (`paused(true)`), which `arm_all` emits. A
        // reload that drops a service removes its entry, survivors stay; and a service in no
        // roster — a minted pool copy — is created by its first state event, `armed`
        // landing it at `idle`.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["boot".to_owned(), "older.chore".to_owned()],
        );
        handle.paused("boot", true);
        handle.seed_service("lunchbox.develop");
        handle.remove_service("older.chore");
        handle.armed("lunchbox.develop.1");

        let mut boot = read_service(&path, "boot").expect("boot present");
        let mut reload = read_service(&path, "lunchbox.develop").expect("seeded");
        assert_eq!(reload["state"], "stopped");
        for counter in ["runs", "failures", "errors"] {
            assert_eq!(reload[counter], 0, "{counter}");
        }
        boot["name"] = serde_json::Value::Null;
        reload["name"] = serde_json::Value::Null;
        assert_eq!(
            boot, reload,
            "parked reload-add matches boot-parked bar name"
        );
        assert!(
            read_service(&path, "older.chore").is_none(),
            "dropped entry gone"
        );
        assert_eq!(
            read_service(&path, "lunchbox.develop.1").expect("lazily created")["state"],
            "idle"
        );
    }

    #[test]
    fn a_queued_wait_reads_queued_and_bills_no_run_time() {
        // End to end over the real fold + the real renderer: a service parked at a
        // lane's door reads `queued` with the lane as its trailing breadcrumb, and its
        // `run` figure does **not** grow while it waits — neither the completed `busy_ms`
        // nor the live `run_started_ms` tail, which is the whole point of the wait
        // sitting outside the run bracket. The acquire then flips it to `busy` with the
        // breadcrumb cleared, and the completing run bills the body alone.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["reindexer".to_owned()],
        );
        handle.armed("reindexer");
        handle.queued("reindexer", "ops.heavy");

        let waiting = read_service(&path, "reindexer").expect("reindexer present");
        assert_eq!(waiting["state"], "queued");
        assert_eq!(waiting["breadcrumb"], "queue ops.heavy");
        assert_eq!(waiting["busy_ms"], 0, "a wait bills no run time");
        assert!(
            waiting["run_started_ms"].is_null(),
            "a wait must not start the run clock: {waiting:?}"
        );
        // The renderer shows it: `queued`, with the lane in the trailing breadcrumb slot a
        // `busy` service uses for its step — and no `run` figure at all. Observed with the
        // daemon **running** (`Some(pid)`), which is when a live tail would be added.
        let snapshot = std::fs::read_to_string(&path).unwrap();
        let report = render_status(Some(&snapshot), Some(7), now_ms() + 600_000, None);
        let line = report
            .lines
            .iter()
            .find(|l| l.contains("reindexer"))
            .expect("the service line");
        assert!(line.contains("queued"), "{line:?}");
        assert!(line.contains("[queue ops.heavy]"), "{line:?}");
        assert!(
            !line.contains("run "),
            "ten minutes of waiting billed as run time: {line:?}"
        );

        // The acquire: `busy`, breadcrumb cleared, and the run clock starts here.
        handle.run_started("reindexer");
        let running = read_service(&path, "reindexer").expect("present");
        assert_eq!(running["state"], "busy");
        assert!(running["breadcrumb"].is_null(), "{running:?}");
        assert!(running["run_started_ms"].as_u64().unwrap() > 0);

        // …and the completed run bills its body alone.
        handle.run_ok("reindexer", 1_200);
        let done = read_service(&path, "reindexer").expect("present");
        assert_eq!(done["state"], "idle");
        assert_eq!(done["busy_ms"], 1_200, "only the body is billed");
    }

    #[test]
    fn a_run_on_no_lane_held_by_the_limit_reads_queued_for_the_machines_run_limit() {
        // A joined machine's service on no lane is announced on the empty lane, which `afkd
        // status` says in words; a service on a lane keeps its lane, limit or not.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["second".to_owned(), "媒体.builder".to_owned()],
        );
        handle.armed("second");
        handle.queued("second", RUN_LIMIT);
        handle.queued("媒体.builder", "ops.heavy");
        let waiting = read_service(&path, "second").expect("second present");
        assert_eq!(waiting["state"], "queued");
        assert_eq!(waiting["breadcrumb"], "the machine's run limit");
        let laned = read_service(&path, "媒体.builder").expect("builder present");
        assert_eq!(laned["breadcrumb"], "queue ops.heavy");

        let snapshot = std::fs::read_to_string(&path).unwrap();
        let report = render_status(Some(&snapshot), Some(7), now_ms(), None);
        let line = report
            .lines
            .iter()
            .find(|l| l.contains("second"))
            .expect("the service line");
        assert!(line.contains("queued"), "{line:?}");
        assert!(line.contains("[the machine's run limit]"), "{line:?}");
    }

    #[test]
    fn the_cloud_block_is_there_only_while_the_daemon_is_joined() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(path.clone(), Path::new("/h/.config/afkd/afkd.conf"), &[]);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&path).expect("status written"))
                .expect("valid json")
        };
        assert!(read().get("cloud").is_none(), "a machine of its own");

        let waiting = CloudStatus {
            server: "https://app.afkd.sh".to_owned(),
            link: LinkState::Waiting,
            configuration: Some("媒体 builds".to_owned()),
            limit: Some(2),
            reason: Some("Connection refused (os error 111)".to_owned()),
            since_ms: 1_762_900_000_000,
            fault: Some(
                "媒体 builds's last save does not run, so it keeps running the one before: \
                 plugin `@acme/jobs` could not be installed: it is not listed"
                    .to_owned(),
            ),
            installing: None,
            unpaid: false,
        };
        handle.set_cloud(Some(waiting.clone()));
        assert_eq!(
            read()["cloud"],
            serde_json::json!({
                "server": "https://app.afkd.sh",
                "link": "waiting",
                "configuration": "媒体 builds",
                "limit": 2,
                "reason": "Connection refused (os error 111)",
                "since_ms": 1_762_900_000_000_u64,
                "fault": "媒体 builds's last save does not run, so it keeps running the one \
                          before: plugin `@acme/jobs` could not be installed: it is not listed",
                "installing": null,
                "unpaid": false,
            })
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&handle.compact_json()).unwrap()["cloud"],
            read()["cloud"],
            "the wire answer carries the same block"
        );

        // The same block again is no change: the file is not rewritten.
        lock(&handle.model).updated_ms = 1;
        handle.set_cloud(Some(waiting));
        assert_eq!(lock(&handle.model).updated_ms, 1);

        handle.set_cloud(None);
        assert!(read().get("cloud").is_none(), "a leave drops the block");
    }

    #[test]
    fn a_mid_run_lane_wait_reads_queued_and_keeps_the_run_clock() {
        // A running run whose `with queue(…)` block waits: the line reads `queued` with the
        // lane as its breadcrumb, and unlike a pre-run wait the run clock started at
        // `run_started` keeps running, since the wait is part of the run. Its close goes back
        // to `busy` on the same clock.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["lun.blocker".to_owned()],
        );
        handle.armed("lun.blocker");
        handle.run_started("lun.blocker");
        let started = read_service(&path, "lun.blocker").expect("present")["run_started_ms"]
            .as_u64()
            .expect("the run clock started");
        handle.run_queued("lun.blocker", "ops.重い-heavy");

        let waiting = read_service(&path, "lun.blocker").expect("present");
        assert_eq!(waiting["state"], "queued");
        assert_eq!(waiting["breadcrumb"], "queue ops.重い-heavy");
        assert_eq!(
            waiting["run_started_ms"], started,
            "the wait restarted the run clock"
        );
        let snapshot = std::fs::read_to_string(&path).unwrap();
        let report = render_status(Some(&snapshot), Some(7), now_ms() + 600_000, None);
        let line = report
            .lines
            .iter()
            .find(|l| l.contains("lun.blocker"))
            .expect("the service line");
        assert!(line.contains("queued"), "{line:?}");
        assert!(line.contains("[queue ops.重い-heavy]"), "{line:?}");
        assert!(
            line.contains("run 10m"),
            "the wait is billed as run time: {line:?}"
        );
        assert!(
            !line.contains("this run"),
            "a lane wait printed a run in flight: {line:?}"
        );

        handle.run_unqueued("lun.blocker");
        let entered = read_service(&path, "lun.blocker").expect("present");
        assert_eq!(entered["state"], "busy");
        assert!(entered["breadcrumb"].is_null(), "{entered:?}");
        assert_eq!(entered["run_started_ms"], started);
        // Back to busy, the line prints the run in flight on the clock the wait kept.
        let snapshot = std::fs::read_to_string(&path).unwrap();
        let report = render_status(Some(&snapshot), Some(7), started + 600_000, None);
        let line = report
            .lines
            .iter()
            .find(|l| l.contains("lun.blocker"))
            .expect("the service line");
        assert!(line.contains("busy"), "{line:?}");
        assert!(line.contains("this run 10m00s"), "{line:?}");

        // A close that lands after the run moved on leaves it where it is.
        handle.run_ok("lun.blocker", 1_200);
        handle.run_unqueued("lun.blocker");
        assert_eq!(
            read_service(&path, "lun.blocker").expect("present")["state"],
            "idle"
        );

        // An `on_start` block's wait is no run's: the service stays where it is.
        handle.run_queued("lun.blocker", "ops.重い-heavy");
        let idle = read_service(&path, "lun.blocker").expect("present");
        assert_eq!(idle["state"], "idle");
        assert!(idle["breadcrumb"].is_null(), "{idle:?}");
    }

    #[test]
    fn a_checking_beat_clears_the_wait_but_never_stomps_a_later_state() {
        // The other close: a claim-bearing beat takes the lane *before* it polls, so it
        // may hold the lane and claim nothing — no `run_started` ever arrives, and
        // without this pair `afkd status` would print `queued [queue …]` forever. Winning
        // the lane is the check's open: it moves the line to `checking`, drops the lane
        // breadcrumb (the wait is over), and bills nothing; the close then returns it to
        // `idle`, guarded on the entry still reading `checking` so neither a finished run
        // nor a `stopping` drain is stomped by it.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["reindexer".to_owned()],
        );
        handle.armed("reindexer");
        handle.queued("reindexer", "ops.heavy");
        handle.checking("reindexer");

        let looking = read_service(&path, "reindexer").expect("reindexer present");
        assert_eq!(looking["state"], "checking", "the wait never handed over");
        assert!(
            looking["breadcrumb"].is_null(),
            "the lane breadcrumb outlived the wait: {looking:?}"
        );
        assert_eq!(looking["busy_ms"], 0, "a check bills no run time");
        assert!(
            looking["run_started_ms"].is_null(),
            "the check started a run clock: {looking:?}"
        );
        // The rendered line names the state and trails no lane.
        let snapshot = std::fs::read_to_string(&path).unwrap();
        let report = render_status(Some(&snapshot), Some(7), now_ms() + 600_000, None);
        let line = report
            .lines
            .iter()
            .find(|l| l.contains("reindexer"))
            .expect("the service line");
        assert!(line.contains("checking"), "{line:?}");
        assert!(!line.contains("[queue ops.heavy]"), "{line:?}");
        assert!(
            !line.contains("run "),
            "the check was billed as run time: {line:?}"
        );

        handle.check_done("reindexer");
        let settled = read_service(&path, "reindexer").expect("present");
        assert_eq!(settled["state"], "idle", "the empty poll never closed");
        assert_eq!(settled["busy_ms"], 0, "a check bills no run time");
        assert!(
            settled["run_started_ms"].is_null(),
            "the close started a run clock: {settled:?}"
        );

        // The claiming beat: the close lands after the run the check started already
        // finished, and must leave that settled entry — its billed `busy_ms` included —
        // exactly as it found it.
        handle.checking("reindexer");
        handle.run_started("reindexer");
        handle.run_ok("reindexer", 1_200);
        handle.check_done("reindexer");
        let ran = read_service(&path, "reindexer").expect("present");
        assert_eq!(ran["state"], "idle");
        assert_eq!(ran["busy_ms"], 1_200, "only the body is billed");
        assert!(ran["last_run"].is_object(), "the run's record survives");

        // The stop-cut race: a drain's `stopping` between the open and this close.
        handle.checking("reindexer");
        handle.stopping("reindexer");
        handle.check_done("reindexer");
        let stopping = read_service(&path, "reindexer").expect("present");
        assert_eq!(
            stopping["state"], "stopping",
            "a late close stomped the drain: {stopping:?}"
        );
    }

    #[test]
    fn mark_exited_stamps_exit_and_reason() {
        // The status file outlives the daemon by design (ADR-0059); a clean shutdown
        // stamps `exited_ms` + `exit_reason` so the surviving file is self-describing
        // rather than frozen mid-state. A fresh handle carries both as `null`; after
        // `mark_exited` they read the exit instant + reason, and `updated_ms` advanced.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["s".to_owned()],
        );

        let fresh: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(fresh["exited_ms"].is_null(), "running: no exit stamp yet");
        assert!(fresh["exit_reason"].is_null());
        let seeded_updated = fresh["updated_ms"].as_u64().unwrap();

        handle.mark_exited("graceful");

        let exited: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            exited["exited_ms"].as_u64().unwrap() > 0,
            "the exit instant is stamped"
        );
        assert_eq!(exited["exit_reason"], "graceful");
        assert!(
            exited["updated_ms"].as_u64().unwrap() >= seeded_updated,
            "\"last seen\" advances to the exit instant"
        );
    }

    #[test]
    fn the_wire_spelling_is_compact_and_the_disk_one_is_pretty() {
        // The pair, pinned together: one model, two renderings of the *same* value. The
        // file is pretty and newline-terminated because an operator `cat`s it
        // (`fold_tracks_runs_failures_and_state` guards that half independently); the wire
        // form rides inside one framed JSON line, where an indent would be paid per service
        // and bought nothing. A future edit that "unifies" them reddens here.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let handle = StatusHandle::new(
            dir.path().join("status.json"),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["lunchbox.develop".to_owned(), "noodles.discuss".to_owned()],
        );
        // One service mid-run, carrying a non-ASCII breadcrumb; one settled, carrying a
        // completed run and its agent usage. Both halves of the document's shape, and the
        // escaping a compact rendering has to survive.
        handle.run_started("lunchbox.develop");
        handle.step_entered("lunchbox.develop", "claim card · München");
        handle.run_started("noodles.discuss");
        handle.run_ok("noodles.discuss", 1_200);
        handle.agent_finished("noodles.discuss", Some(3), Some(184_320), Some(4.02));

        let disk = std::fs::read_to_string(dir.path().join("status.json")).expect("written");
        let wire = handle.compact_json();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&wire).expect("wire json"),
            serde_json::from_str::<serde_json::Value>(&disk).expect("disk json"),
            "the two spellings must describe the same daemon"
        );
        assert!(!wire.ends_with('\n'), "the wire form is one line: {wire:?}");
        assert!(
            !wire.contains("\n  \""),
            "the wire form is compact: {wire:?}"
        );
        assert!(disk.ends_with('\n'), "the disk form ends in a newline");
        assert!(disk.contains("\n  \""), "the disk form is 2-space indented");
        // The non-ASCII breadcrumb crosses both spellings intact — the wire one is what a
        // remote report renders from.
        assert!(wire.contains("München"), "{wire}");
    }
}
