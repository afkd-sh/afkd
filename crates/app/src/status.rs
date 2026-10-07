//! The per-home status snapshot (ADR-0059): a running headless daemon folds its
//! [`Reporter`](afkd_engine::report::Reporter) events into a small per-service model
//! and writes it, atomically, to `~/.local/state/afkd/status.json` on each event. `afkd
//! status` reads that snapshot (plus the run-lock for liveness) and renders it.
//!
//! Times are stored as **epoch milliseconds**, so the reader computes *relative*
//! ages ("up 2h14m", "last run 8s ago") with no calendar library — relative ages
//! are what a status view actually wants, and they need no zone handling. The write
//! is best-effort: a status-file fault never disturbs the run (the snapshot is an
//! observability side-channel, not run state).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch, or 0 if the clock is before it (never, in
/// practice). The one wall-clock read the snapshot needs; also the "now" the
/// `afkd status` reader passes to [`render_status`] for relative ages.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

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
    /// The lifecycle state: `starting` / `idle` / `queued` / `checking` / `busy` /
    /// `stopping` / `stopped` / `crashed`. Folded from the arm/lane/check/run/pause/crash
    /// events.
    state: String,
    /// Completed (successful) runs.
    runs: u64,
    /// Faulted runs.
    failures: u64,
    /// afkd-side (non-run) diagnostics — poll/claim/lifecycle errors.
    errors: u64,
    /// The last step breadcrumb entered inside the current run (cleared at run end).
    breadcrumb: Option<String>,
    /// The most recent fault/crash reason.
    last_error: Option<String>,
    /// The last completed run.
    last_run: Option<LastRun>,
    /// Cumulative agent usage folded from `agent_finished`.
    tokens: u64,
    turns: u64,
    cost: f64,
    /// Cumulative wall time of completed runs, in milliseconds. Mirrors the info
    /// view's `CardModel::busy_total`; the reader adds the in-flight tail for a
    /// live daemon.
    busy_ms: u64,
    /// The start stamp (epoch ms) of an in-flight run, `None` when idle. Mirrors
    /// `in_flight_since`; the reader turns it into the live remainder of "busy".
    run_started_ms: Option<u64>,
}

/// The folded, serializable status of a running daemon.
#[derive(Debug)]
struct StatusModel {
    pid: u32,
    config_path: String,
    started_ms: u64,
    updated_ms: u64,
    /// When the daemon exited cleanly (epoch ms), `None` while running. Stamped on a
    /// graceful/forced shutdown so a raw read of the surviving file is self-describing
    /// — a crash (SIGKILL/panic) writes nothing and the lock cross-check stays the
    /// backstop (ADR-0059).
    exited_ms: Option<u64>,
    /// Why the daemon exited (`"graceful"` / `"forced"`), `None` while running.
    exit_reason: Option<String>,
    /// Per-service state, name-ordered so the rendered output is stable.
    services: BTreeMap<String, ServiceState>,
}

/// The coarse state a **parked** service reads as on both operator surfaces — `afkd
/// status` (via [`StatusHandle::seed_service`]) and the `afkd top` wire seed. A hot
/// reload never arms, so it is the state *every* reload-added service enters with,
/// whatever its `autostart` (ADR-0028/ADR-0043).
///
/// Boot does not come through here: [`StatusModel::new`] seeds every service `starting`
/// unconditionally, and the parked ones settle to `stopped` on the
/// `service_paused(true)` edge `arm_all` emits. A reload-added service has no such edge,
/// so the seed lands it at its settled state directly.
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
                        state: "starting".to_string(),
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
        }
    }

    /// Mutate the named service's state, creating it if a reload added it after seed.
    fn service_mut(&mut self, name: &str) -> &mut ServiceState {
        self.services.entry(name.to_string()).or_default()
    }

    /// The status document as a value — the one place its shape is spelled. Both
    /// spellings below render *this*: [`to_json`](Self::to_json) for the file and
    /// [`to_compact_json`](Self::to_compact_json) for the wire, so the two transports
    /// cannot describe a daemon differently.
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
        serde_json::json!({
            "pid": self.pid,
            "config_path": self.config_path,
            "started_ms": self.started_ms,
            "updated_ms": self.updated_ms,
            "exited_ms": self.exited_ms,
            "exit_reason": self.exit_reason,
            "services": services,
        })
    }

    /// Serialize to the **on-disk** JSON document.
    fn to_json(&self) -> String {
        let value = self.to_value();
        // Pretty-print: these are operator-`cat`ed diagnostic files. Fall back to
        // compact on the can't-happen serialize error rather than panic — `flush`
        // is best-effort. Trailing newline is the "text file ends in \n" nicety;
        // readers use `from_str`, which ignores it.
        let mut s = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        s.push('\n');
        s
    }

    /// Serialize to the **wire** JSON document (ADR-0079 §2b): the same value, compact and
    /// with no trailing newline. Nothing reads it as a text file — it rides inside one
    /// `Meta::Status` frame, which the codec caps at `MAX_LINE` — so the disk form's
    /// indentation would be paid for on every service and bought nothing.
    fn to_compact_json(&self) -> String {
        self.to_value().to_string()
    }
}

/// A live status handle a headless run holds: the snapshot model plus the file it
/// writes on each fold. Cheap to `update` — one `Mutex`, one atomic file write.
#[derive(Debug)]
pub(crate) struct StatusHandle {
    path: PathBuf,
    model: Mutex<StatusModel>,
}

impl StatusHandle {
    /// Seed the snapshot for a run with `service_names` and write the initial file.
    /// `path` is `~/.local/state/afkd/status.json` (ADR-0059).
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

    /// Fold one change into the model, stamp `updated`, and rewrite the file.
    fn update(&self, f: impl FnOnce(&mut StatusModel)) {
        {
            let mut model = self.model.lock().unwrap_or_else(|p| p.into_inner());
            f(&mut model);
            model.updated_ms = now_ms();
        }
        self.flush();
    }

    /// Write the current model to `path` atomically (temp file + rename), best-effort.
    fn flush(&self) {
        let json = {
            let model = self.model.lock().unwrap_or_else(|p| p.into_inner());
            model.to_json()
        };
        crate::atomic::write_atomic_json(&self.path, json.as_bytes());
    }

    /// The current model as the **wire** status document (ADR-0079 §2b) — what the host
    /// answers a [`Command::Status`](crate::proto::Command::Status) query with. Takes the
    /// model lock, renders, releases: the caller frames and sends outside every lock it
    /// holds, exactly as the host's other fan-out seams do.
    pub(crate) fn compact_json(&self) -> String {
        let model = self.model.lock().unwrap_or_else(|p| p.into_inner());
        model.to_compact_json()
    }

    /// How long `service`'s last completed run took, in milliseconds — the `run 36s`
    /// `afkd status` shows — or `None` when it has not finished a run since the daemon
    /// started. A graceful quit orders a service that keeps no run records by it
    /// (ADR-0026's 2026-10-07 amendment).
    pub(crate) fn last_run_ms(&self, service: &str) -> Option<u64> {
        let model = self.model.lock().unwrap_or_else(|p| p.into_inner());
        model
            .services
            .get(service)?
            .last_run
            .as_ref()
            .map(|run| run.duration_ms)
    }

    // --- the folds, one per meaningful Reporter event -----------------------

    /// The service armed (`init` succeeded, trigger about to poll): now idle.
    pub(crate) fn armed(&self, service: &str) {
        self.update(|m| m.service_mut(service).state = "idle".to_string());
    }

    /// A run is parked at a `queue` lane's door: its own state, with the lane as the
    /// breadcrumb. Neither `busy_ms` nor `run_started_ms` is touched — the run has not
    /// begun, so the `run` figure must not grow while it waits; the `run_started` that
    /// follows on acquire clears both this state and this breadcrumb — or, for a
    /// claim-bearing beat that may claim nothing, [`checking`](Self::checking).
    pub(crate) fn queued(&self, service: &str, queue: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.state = "queued".to_string();
            s.breadcrumb = Some(format!("queue {queue}"));
        });
    }

    /// A poller's beat is asking its vendor for work: its own state, and the lane
    /// breadcrumb goes — the wait is over, so a `[queue heavy]` must not trail a `checking`
    /// line. The check folds no breadcrumb of its own. `busy_ms`/`run_started_ms` are
    /// untouched, exactly as for [`queued`](Self::queued): the check may claim nothing, and
    /// the `run_started` that follows a claim is what starts the run clock.
    pub(crate) fn checking(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.state = "checking".to_string();
            s.breadcrumb = None;
        });
    }

    /// The check is over and no run is left running: back to idle. Guarded on the entry
    /// still reading `checking`, because this close lands *after* whatever the check
    /// started — a `busy`/`armed` run or a `stopping` drain must never be stomped back to
    /// idle by it. `busy_ms`/`run_started_ms` are untouched — the check was never billed.
    pub(crate) fn check_done(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            if s.state == "checking" {
                s.state = "idle".to_string();
            }
        });
    }

    /// A run began: mark the service busy and clear any stale step breadcrumb.
    pub(crate) fn run_started(&self, service: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.state = "busy".to_string();
            s.breadcrumb = None;
            s.run_started_ms = Some(now_ms());
        });
    }

    /// A breadcrumb-worthy step was entered inside the current run.
    pub(crate) fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.update(|m| m.service_mut(service).breadcrumb = Some(breadcrumb.to_string()));
    }

    /// A run finished successfully: count it, record the last run, return to idle.
    pub(crate) fn run_ok(&self, service: &str, duration_ms: u64) {
        self.update(|m| {
            let now = now_ms();
            let s = m.service_mut(service);
            s.runs += 1;
            s.state = "idle".to_string();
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

    /// A run faulted: count the failure, record the reason + last run, return to idle.
    pub(crate) fn run_failed(&self, service: &str, reason: &str, duration_ms: u64) {
        self.update(|m| {
            let now = now_ms();
            let s = m.service_mut(service);
            s.failures += 1;
            s.state = "idle".to_string();
            s.breadcrumb = None;
            s.busy_ms += duration_ms;
            s.run_started_ms = None;
            s.last_error = Some(reason.to_string());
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
            s.turns += turns.unwrap_or(0) as u64;
            s.tokens += tokens.unwrap_or(0);
            s.cost += cost.unwrap_or(0.0);
        });
    }

    /// An afkd-side (non-run) diagnostic — poll/claim/lifecycle error.
    pub(crate) fn service_error(&self, service: &str, reason: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.errors += 1;
            s.last_error = Some(reason.to_string());
        });
    }

    /// The service exited involuntarily (its `init` faulted): mark it crashed.
    pub(crate) fn crashed(&self, service: &str, reason: &str) {
        self.update(|m| {
            let s = m.service_mut(service);
            s.state = "crashed".to_string();
            s.last_error = Some(reason.to_string());
        });
    }

    /// A control pause/resume: mark the service stopped (paused) or starting (resumed).
    /// The resume edge fires before the re-armed thread runs its `init`, so `starting` —
    /// this file's own boot vocabulary (`StatusModel::new`) — is what it means; `armed`
    /// arrives on its own edge once `init` returns.
    pub(crate) fn paused(&self, service: &str, paused: bool) {
        self.update(|m| {
            m.service_mut(service).state = if paused { "stopped" } else { "starting" }.to_string();
        });
    }

    /// A graceful-drain stop is transitioning this running service to stopping.
    pub(crate) fn stopping(&self, service: &str) {
        self.update(|m| m.service_mut(service).state = "stopping".to_string());
    }

    /// The daemon exited cleanly (ADR-0059): stamp `exited_ms` + `reason` so the file
    /// — which outlives the process by design — reads as gone rather than lying frozen
    /// at its last live state. `update` refreshes `updated_ms`, so "last seen" lands at
    /// the exit instant. Called once by `run_headless` after the supervisor drains.
    pub(crate) fn mark_exited(&self, reason: &str) {
        self.update(|m| {
            m.exited_ms = Some(now_ms());
            m.exit_reason = Some(reason.to_string());
        });
    }

    /// A reload added `name`: seed a fresh entry at [`PARKED_STATE`] so `afkd status`
    /// lists it immediately, matching a boot-config parked service of the same shape. A
    /// hot reload never arms the add, whatever its `autostart`, so parked is the whole
    /// story here. The engine's `Insert` emits no reporter event for a parked add, so
    /// without this seed the service would only surface lazily on its first run — and a
    /// parked one never runs. A fresh insert is the right semantics: an added service
    /// names one not yet in the snapshot.
    pub(crate) fn seed_service(&self, name: &str) {
        self.update(|m| {
            m.services.insert(
                name.to_string(),
                ServiceState {
                    state: PARKED_STATE.to_string(),
                    ..Default::default()
                },
            );
        });
    }

    /// A reload dropped `name` (removed and not running): remove its entry so the
    /// snapshot's service set stays in step with the config. An *orphaned* service
    /// (removed but still running) keeps its live entry and is not passed here.
    pub(crate) fn remove_service(&self, name: &str) {
        self.update(|m| {
            m.services.remove(name);
        });
    }
}

// --- the read side: `afkd status` -----------------------------------------

/// A one-line-per-service rendering of a status snapshot, plus the header, for the
/// `afkd status` command. Built from the on-disk JSON + a liveness verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// The lines to print (header first, then one per service). Rendering-agnostic so
    /// the CLI owns the terminal and this stays unit-testable.
    pub lines: Vec<String>,
    /// Whether a daemon is currently running (the run-lock is held).
    pub running: bool,
}

/// Render a [`StatusReport`] from the status-file JSON (`snapshot`, `None` if the file
/// is missing) and the live pid (`Some` iff a daemon holds the run-lock). `now_ms` is
/// injected so the relative ages are testable. Never fails: a missing/garbled file
/// still yields a truthful "not running / no snapshot" report.
///
/// `endpoint` names the daemon that answered when the document came off the **wire** —
/// a remote `afkd @orion status` (ADR-0079 §2b) — and prefixes the header line
/// `afkd@orion:8788: …` so nothing is silent about which daemon reported. `None` is the
/// local read, whose header stays the bare `afkd: …`. Only the header takes it: the
/// service lines are one document rendered one way on both transports.
pub fn render_status(
    snapshot: Option<&str>,
    running_pid: Option<u32>,
    now_ms: u64,
    endpoint: Option<&str>,
) -> StatusReport {
    let running = running_pid.is_some();
    let value = snapshot.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    let who = endpoint.map_or_else(|| "afkd".to_string(), |e| format!("afkd@{e}"));

    let mut lines = Vec::new();
    match (&value, running_pid) {
        (Some(v), Some(pid)) => {
            let up = now_ms.saturating_sub(v["started_ms"].as_u64().unwrap_or(now_ms));
            lines.push(format!(
                "{who}: running (pid {pid}, up {})",
                human_duration(up)
            ));
        }
        (Some(v), None) => {
            let ago = now_ms.saturating_sub(v["updated_ms"].as_u64().unwrap_or(now_ms));
            lines.push(format!(
                "{who}: not running (last seen {} ago)",
                human_duration(ago)
            ));
        }
        (None, Some(pid)) => lines.push(format!(
            "{who}: running (pid {pid}); no status snapshot yet"
        )),
        (None, None) => lines.push(format!("{who}: not running")),
    }

    if let Some(v) = &value {
        if let Some(services) = v["services"].as_array() {
            // Run-wide usage clause: tokens + cost summed across services, the same fold
            // the `afkd top` client's dashboard header does over the wire snapshot
            // (`DashboardModel::total_tokens`/`total_cost`, `crates/tui/src/model.rs`).
            // Appended to the header line whenever a snapshot is present (running or
            // stopped-with-snapshot).
            let tokens: u64 = services
                .iter()
                .map(|s| s["tokens"].as_u64().unwrap_or(0))
                .sum();
            let cost: f64 = services
                .iter()
                .map(|s| s["cost"].as_f64().unwrap_or(0.0))
                .sum();
            lines[0].push_str(&format!(" · {tokens} tok · ${cost:.2}"));

            for s in services {
                lines.push(render_service_line(s, running, now_ms));
            }
        }
    }

    StatusReport { lines, running }
}

/// One aligned status line for a service value. `running` gates the live in-flight tail
/// of the "busy" figure: a frozen snapshot from a stopped daemon shows completed-run
/// time only, so a dead run's clock does not keep ticking against `now`.
fn render_service_line(s: &serde_json::Value, running: bool, now_ms: u64) -> String {
    let name = s["name"].as_str().unwrap_or("?");
    let state = s["state"].as_str().unwrap_or("?");
    let runs = s["runs"].as_u64().unwrap_or(0);
    let failures = s["failures"].as_u64().unwrap_or(0);
    let cost = s["cost"].as_f64().unwrap_or(0.0);

    // Total run time = completed-run wall time + the live tail of an in-flight run
    // (only while the daemon runs), mirroring the info view's "Total run time".
    let busy_ms = s["busy_ms"].as_u64().unwrap_or(0);
    let tail = match (running, s["run_started_ms"].as_u64()) {
        (true, Some(since)) => now_ms.saturating_sub(since),
        _ => 0,
    };
    let total_run = busy_ms + tail;

    let mut line = format!("  {name:<20} {state:<9} runs {runs}  fail {failures}");
    if total_run > 0 {
        line.push_str(&format!("  run {}", human_duration(total_run)));
    }
    if cost > 0.0 {
        line.push_str(&format!("  ${cost:.2}"));
    }
    // A busy service shows what step it is on and a queued one the lane it is parked at;
    // an idle one shows how long since its last run.
    if matches!(state, "busy" | "queued") {
        if let Some(crumb) = s["breadcrumb"].as_str() {
            line.push_str(&format!("  [{crumb}]"));
        }
    } else if let Some(lf) = s["last_run"].as_object() {
        let ago = now_ms.saturating_sub(lf.get("at_ms").and_then(|v| v.as_u64()).unwrap_or(now_ms));
        let outcome = lf.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
        line.push_str(&format!("  last {outcome} {} ago", human_duration(ago)));
    }
    line
}

/// A compact human duration from milliseconds: `2h14m`, `3m08s`, `12s`, `450ms`. `pub(crate)`
/// so the run listing ([`crate::runs`]) renders its `WHEN`/`TOOK` columns in the **same**
/// duration vocabulary this report uses — one spelling of "how long" across the two read
/// commands, not two.
pub(crate) fn human_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs == 0 {
        return format!("{ms}ms");
    }
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_tracks_runs_failures_and_state() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["s".to_string()],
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

    /// Read back the on-disk snapshot and return the service object named `name`, if any.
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
    fn seed_service_is_always_parked() {
        // A reload-added service is seeded parked (`stopped`) with zero counters, so `afkd
        // status` lists it immediately without a run. Its `autostart` does not enter into
        // it: a hot reload never arms, so there is one seed state, not two.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(path.clone(), Path::new("/h/.config/afkd/afkd.conf"), &[]);

        handle.seed_service("b");

        let svc = read_service(&path, "b").expect("b seeded");
        assert_eq!(svc["state"], "stopped");
        assert_eq!(svc["runs"], 0);
        assert_eq!(svc["failures"], 0);
        assert_eq!(svc["errors"], 0);
    }

    #[test]
    fn remove_service_drops_the_entry() {
        // A reload that drops a service removes it from the snapshot; survivors stay.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["a".to_string(), "b".to_string()],
        );

        handle.remove_service("b");

        assert!(read_service(&path, "a").is_some(), "survivor kept");
        assert!(read_service(&path, "b").is_none(), "dropped entry gone");
    }

    #[test]
    fn reload_added_parked_matches_boot_parked() {
        // Parity: a reload-added parked service and a boot-config parked service of
        // the same shape are byte-identical in status.json bar their name. The boot-parked
        // net state is modelled by its settling edge (`paused(true)`), which the boot path
        // emits via `arm_all`.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(
            path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["boot".to_string()],
        );
        handle.paused("boot", true);
        handle.seed_service("reload");

        let mut boot = read_service(&path, "boot").expect("boot present");
        let mut reload = read_service(&path, "reload").expect("reload present");
        boot["name"] = serde_json::Value::Null;
        reload["name"] = serde_json::Value::Null;
        assert_eq!(
            boot, reload,
            "parked reload-add matches boot-parked bar name"
        );
    }

    #[test]
    fn lazy_create_still_works_without_seed() {
        // A service that runs before any explicit seed is still lazily created by the
        // state-event path; `armed` lands it at `idle`.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("status.json");
        let handle = StatusHandle::new(path.clone(), Path::new("/h/.config/afkd/afkd.conf"), &[]);

        handle.armed("z");

        assert_eq!(
            read_service(&path, "z").expect("z lazily created")["state"],
            "idle"
        );
    }

    #[test]
    fn a_queued_wait_reads_queued_and_bills_no_run_time() {
        // A service parked at a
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
            &["reindexer".to_string()],
        );
        handle.armed("reindexer");
        handle.queued("reindexer", "ops::heavy");

        let waiting = read_service(&path, "reindexer").expect("reindexer present");
        assert_eq!(waiting["state"], "queued");
        assert_eq!(waiting["breadcrumb"], "queue ops::heavy");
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
        assert!(line.contains("[queue ops::heavy]"), "{line:?}");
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
            &["reindexer".to_string()],
        );
        handle.armed("reindexer");
        handle.queued("reindexer", "ops::heavy");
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
        assert!(!line.contains("[queue ops::heavy]"), "{line:?}");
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
            &["s".to_string()],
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
    fn render_shows_total_run_time() {
        // A busy service mid-run: 5s of completed runs plus a live tail from a run
        // started at 1000, observed at 11000 (10s in flight).
        let snapshot = r#"{"pid":7,"config_path":"c","started_ms":0,"updated_ms":11000,
            "services":[{"name":"s","state":"busy","runs":2,"failures":0,"errors":0,
              "breadcrumb":null,"last_error":null,"last_run":null,
              "tokens":0,"turns":0,"cost":0.0,"busy_ms":5000,"run_started_ms":1000}]}"#;
        // Running: completed 5s + live 10s == 15s.
        let live = render_status(Some(snapshot), Some(7), 11_000, None);
        assert!(live.lines[1].contains("run 15s"), "{:?}", live.lines);
        // Stopped: the dead run's clock is frozen — completed time only.
        let dead = render_status(Some(snapshot), None, 11_000, None);
        assert!(dead.lines[1].contains("run 5s"), "{:?}", dead.lines);
        assert!(!dead.lines[1].contains("run 15s"), "{:?}", dead.lines);
    }

    #[test]
    fn render_header_shows_aggregate_usage() {
        let snapshot = r#"{"pid":7,"config_path":"c","started_ms":0,"updated_ms":1000,
            "services":[
              {"name":"a","state":"idle","runs":0,"failures":0,"errors":0,
               "breadcrumb":null,"last_error":null,"last_run":null,
               "tokens":100,"turns":0,"cost":1.20,"busy_ms":0,"run_started_ms":null},
              {"name":"b","state":"idle","runs":0,"failures":0,"errors":0,
               "breadcrumb":null,"last_error":null,"last_run":null,
               "tokens":400,"turns":0,"cost":0.55,"busy_ms":0,"run_started_ms":null}]}"#;
        let report = render_status(Some(snapshot), Some(7), 1000, None);
        assert!(report.lines[0].contains("500 tok"), "{:?}", report.lines);
        assert!(report.lines[0].contains("$1.75"), "{:?}", report.lines);
        // Never-run services stay calm: no `run` token on their lines.
        assert!(!report.lines[1].contains("run "), "{:?}", report.lines);
        assert!(!report.lines[2].contains("run "), "{:?}", report.lines);
    }

    #[test]
    fn render_reports_running_with_uptime_and_services() {
        let snapshot = r#"{"pid":4123,"config_path":"/h/.config/afkd/afkd.conf",
            "started_ms":1000,"updated_ms":5000,
            "services":[{"name":"stlkr2","state":"busy","runs":12,"failures":1,"errors":0,
              "breadcrumb":"run_agent","last_error":null,"last_run":null,
              "tokens":0,"turns":0,"cost":18.4}]}"#;
        let report = render_status(Some(snapshot), Some(4123), 1000 + 2 * 3600 * 1000, None);
        assert!(report.running);
        assert!(
            report.lines[0].contains("running (pid 4123, up 2h00m)"),
            "{:?}",
            report.lines
        );
        assert!(report.lines[1].contains("stlkr2"));
        assert!(report.lines[1].contains("busy"));
        assert!(report.lines[1].contains("[run_agent]"));
        assert!(report.lines[1].contains("$18.40"));
    }

    #[test]
    fn render_reports_not_running_when_lock_is_free() {
        let snapshot =
            r#"{"pid":9,"config_path":"c","started_ms":0,"updated_ms":1000,"services":[]}"#;
        let report = render_status(Some(snapshot), None, 61_000, None);
        assert!(!report.running);
        assert!(
            report.lines[0].contains("not running"),
            "{:?}",
            report.lines
        );
        assert!(report.lines[0].contains("last seen"), "{:?}", report.lines);
    }

    #[test]
    fn render_handles_a_missing_snapshot() {
        assert!(render_status(None, None, 0, None).lines[0].contains("not running"));
        assert!(render_status(None, Some(7), 0, None).lines[0].contains("no status snapshot"));
    }

    #[test]
    fn a_remote_header_names_the_endpoint_and_a_local_one_stays_bare() {
        // ADR-0079 §2b: a report read off another daemon's wire says whose it is, in the
        // header and nowhere else. Driven over every header arm — a snapshot with a live
        // pid, a snapshot without one, and both no-snapshot arms — because each formats its
        // own line and a missed one would silently report as the local daemon.
        let snapshot =
            r#"{"pid":8123,"config_path":"c","started_ms":0,"updated_ms":1000,"services":[]}"#;
        let endpoint = "orion:8788";
        for (snap, pid) in [
            (Some(snapshot), Some(8123)),
            (Some(snapshot), None),
            (None, Some(8123)),
            (None, None),
        ] {
            let local = render_status(snap, pid, 61_000, None);
            let remote = render_status(snap, pid, 61_000, Some(endpoint));
            assert!(
                local.lines[0].starts_with("afkd: "),
                "the local header stays bare: {:?}",
                local.lines[0]
            );
            assert!(
                !local.lines[0].contains('@'),
                "a local report names no endpoint: {:?}",
                local.lines[0]
            );
            assert_eq!(
                remote.lines[0],
                local.lines[0].replacen("afkd:", &format!("afkd@{endpoint}:"), 1),
                "the two headers differ only by the endpoint insertion"
            );
        }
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
            &[
                "lunchbox::develop".to_string(),
                "noodles::discuss".to_string(),
            ],
        );
        // One service mid-run, carrying a non-ASCII breadcrumb; one settled, carrying a
        // completed run and its agent usage. Both halves of the document's shape, and the
        // escaping a compact rendering has to survive.
        handle.run_started("lunchbox::develop");
        handle.step_entered("lunchbox::develop", "claim card · München");
        handle.run_started("noodles::discuss");
        handle.run_ok("noodles::discuss", 1_200);
        handle.agent_finished("noodles::discuss", Some(3), Some(184_320), Some(4.02));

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

    #[test]
    fn human_duration_is_compact() {
        // Mid-band, one per unit.
        assert_eq!(human_duration(450), "450ms");
        assert_eq!(human_duration(12_000), "12s");
        assert_eq!(human_duration(188_000), "3m08s");
        assert_eq!(human_duration(8_040_000), "2h14m");
        // The switch points, where an off-by-one actually lives: each unit's last value
        // and the first value of the next one, plus zero and the zero-padding boundary.
        assert_eq!(human_duration(0), "0ms");
        assert_eq!(human_duration(999), "999ms");
        assert_eq!(human_duration(1_000), "1s");
        assert_eq!(human_duration(59_000), "59s");
        assert_eq!(human_duration(60_000), "1m00s");
        assert_eq!(
            human_duration(69_000),
            "1m09s",
            "the seconds field is zero-padded"
        );
        assert_eq!(human_duration(3_599_000), "59m59s");
        assert_eq!(human_duration(3_600_000), "1h00m");
        assert_eq!(
            human_duration(3_659_000),
            "1h00m",
            "sub-minute detail is dropped"
        );
    }
}
