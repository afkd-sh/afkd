//! The system-side host-readiness **probe executor** (ADR-0014 §7/§9): the
//! OS-touching half of the readiness seam, turning a construct's OS-free
//! [`HostRequirement`] declarations into verdicts against the **real** host.
//!
//! This is the execution counterpart to the OS-free declaration in
//! `afkd-engine` ([`afkd_engine::readiness`]), mirroring the confinement
//! seam's split (ADR-0008/0011 §6): the engine/providers *declare* a need as data,
//! and this module *executes* it — PATH resolution, a benign `--version`-class
//! spawn, a `Confiner` confine dry-run — and nothing here is config-aware or
//! vendor-aware. The wiring (`afkd-app`) gathers the declarations and drives
//! [`probe_host`].
//!
//! ## Contract: time-bounded, fault-isolated, collect-all (ADR-0014 §6)
//!
//! - **Time-bounded.** A probe that spawns waits at most [`PROBE_TIMEOUT`]; a hung
//!   binary is killed (through the same chokepoint's group escalation) and reported
//!   **indeterminate**, never left to stall the command.
//! - **Fault-isolated.** A probe that errors or panics is **caught**
//!   ([`std::panic::catch_unwind`]) and turned into a clean **indeterminate**
//!   outcome — never an uncaught panic or stack trace. One bad probe cannot sink
//!   the others.
//! - **Collect-all.** Every requirement is probed and every gap reported in one
//!   pass; this never stops at the first failure.
//! - **Indeterminate counts as not-ready** for the gate (ADR-0014 §6): a gate
//!   cannot certify what it could not check. The *outcome* records the distinction
//!   (ready / not-ready / indeterminate); collapsing it to the exit code is the
//!   caller's job.
//!
//! ## Reuses the single spawn chokepoint
//!
//! The executable probe spawns through the **one** spawn chokepoint
//! ([`crate::subprocess::ChildProcessGroups::spawn_in_group`]) — no second spawn
//! path — so the benign probe is group-tracked and killable exactly like a real
//! launch. The confinable probe spawns **nothing**: it composes the stack
//! (`afkd_sandbox::compose`) and asks the platform-selected
//! [`afkd_sandbox::Confiner`] for a [`LaunchPlan`](afkd_engine::sandbox::LaunchPlan)
//! (a dry-run of the ADR-0011 §5
//! fail-closed check, without spawning the workload). Having no run behind it, that
//! composition binds a deferred `@{run:KEY}` path against a **stand-in** run context
//! ([`afkd_engine::run_ref::probe_context`], ADR-0014 §7) — it asks whether this host can
//! confine this *shape* of policy, so it needs *a* path, never a directory it creates —
//! and the row discloses the stand-in when the policy named a run path.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use afkd_engine::readiness::HostRequirement;
use afkd_engine::sandbox::{SandboxStack, SpawnDirs};
use afkd_sandbox::{compose, Confiner};

use crate::subprocess::{ChildProcessGroups, SpawnSpec, SpawnStdio};

/// How long a spawning probe is allowed to run before it is killed and reported
/// **indeterminate** (ADR-0014 §6: a hung probe cannot stall the command). A
/// benign `--version`-class call returns near-instantly; this is the generous
/// ceiling that catches a wedged binary.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the host satisfied one probe (ADR-0014 §6). The gate collapses the
/// three to two (ready ⇒ pass; the other two ⇒ fail), but the executor keeps the
/// distinction so the caller can render *why* (Slice C polish).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The tool resolved and ran / the backend can confine the policy here.
    Ready,
    /// The tool is absent or unrunnable / no backend can confine here. A
    /// determinate **no** — the host lacks the capability.
    NotReady,
    /// The probe itself could not run (spawn errored, timed out, panicked,
    /// permission denied). "Could not determine" — counted as **fail** by the gate
    /// (ADR-0014 §6), distinct in wording from `NotReady`.
    Indeterminate,
}

impl ProbeOutcome {
    /// Whether this outcome **passes** the readiness gate (ADR-0014 §6): only
    /// [`ProbeOutcome::Ready`] passes; both [`ProbeOutcome::NotReady`] and
    /// [`ProbeOutcome::Indeterminate`] fail (a gate cannot certify what it could
    /// not check).
    pub fn is_ready(self) -> bool {
        matches!(self, ProbeOutcome::Ready)
    }
}

/// One probed requirement: a short label, its [`ProbeOutcome`], and a
/// human-readable reason for a gap (ADR-0014 §8). The reason is truthful but its
/// wording polish is Slice C.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFinding {
    /// A short label naming the *kind* of what was probed: the program name for an
    /// executable probe, the constant `sandbox` for a confinement probe.
    pub label: String,
    /// The specific target the check certifies, when there is one to disambiguate:
    /// `Some(policy_name)` for a sandbox probe (the `in_sandbox NAME`), `None` for an
    /// executable probe (whose `label` already is its identity). The renderer uses it
    /// to name each sandbox row and derive the `sandbox/<name>` summary identity.
    pub target: Option<String>,
    /// Whether the host satisfied it.
    pub outcome: ProbeOutcome,
    /// A human-readable reason — the success detail for a ready probe, or the gap
    /// for a not-ready / indeterminate one (ADR-0014 §8).
    pub reason: String,
}

/// The structured host-readiness verdict over a config's gathered requirements
/// (ADR-0014 §4/§8): one [`ProbeFinding`] per probe, in declaration order. Carries
/// the collect-all result; the caller maps it to the exit code (0 ready / 3 not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadinessReport {
    /// One finding per probed requirement, in the order the requirements were
    /// gathered from the constructed graph (ADR-0014 §7).
    pub findings: Vec<ProbeFinding>,
}

impl ReadinessReport {
    /// Whether **every** probe passed the gate (ADR-0014 §6): the host is ready iff
    /// no finding is not-ready or indeterminate. An empty report (no requirement
    /// declared anywhere) is vacuously ready.
    pub fn is_ready(&self) -> bool {
        self.findings.iter().all(|f| f.outcome.is_ready())
    }
}

/// Probe the real host for every gathered [`HostRequirement`], collecting **all**
/// findings in one pass (ADR-0014 §6) — the system-side execution the wiring
/// drives after gathering declarations from the constructed graph (§7/§9).
///
/// `confiner` is the platform-selected backend (`Some`) or `None` when this
/// platform has no confinement backend; it is consulted only by a
/// [`HostRequirement::Confinable`] probe. `process_groups` is the shared spawn
/// chokepoint a [`HostRequirement::Executable`] probe spawns its benign call
/// through — the same and only spawn path (ADR-0014 §3).
///
/// Each probe is **time-bounded** and **fault-isolated**: a hang is killed and a
/// panic/error caught, both reported [`ProbeOutcome::Indeterminate`] (ADR-0014
/// §6), so one bad probe never sinks the others or the command.
pub fn probe_host(
    requirements: &[HostRequirement],
    confiner: Option<&dyn Confiner>,
    process_groups: &Arc<ChildProcessGroups>,
) -> ReadinessReport {
    let findings = requirements
        .iter()
        .map(|req| probe_one(req, confiner, process_groups))
        .collect();
    ReadinessReport { findings }
}

/// Probe one requirement, catching any panic into a clean indeterminate finding
/// (ADR-0014 §6 fault isolation) so a misbehaving probe never escapes as a stack
/// trace or sinks the pass.
fn probe_one(
    req: &HostRequirement,
    confiner: Option<&dyn Confiner>,
    process_groups: &Arc<ChildProcessGroups>,
) -> ProbeFinding {
    // A short label for the finding row (ADR-0014 §8): the program name for an
    // executable probe, `sandbox` for the confinement probe, `skill` for the
    // skill-resolution probe. The target disambiguates a sandbox or skill row (its
    // name); an executable row's label already is its identity, so it carries none.
    let (label, target) = match req {
        HostRequirement::Executable { program, .. } => (program.clone(), None),
        HostRequirement::Confinable { name, .. } => ("sandbox".to_string(), Some(name.clone())),
        HostRequirement::Skill { name, .. } => ("skill".to_string(), Some(name.clone())),
    };
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match req {
        HostRequirement::Executable {
            program,
            probe_args,
        } => probe_executable(program, probe_args, process_groups),
        HostRequirement::Confinable { stack, .. } => probe_confinable(stack, confiner),
        HostRequirement::Skill {
            candidates,
            bundled,
            ..
        } => probe_skill(candidates, *bundled),
    }));
    match caught {
        Ok((outcome, reason)) => ProbeFinding {
            label,
            target,
            outcome,
            reason,
        },
        // A probe that panicked is caught and turned into a clean indeterminate
        // (ADR-0014 §6: robustness is reporting cleanly, not passing leniently).
        Err(_) => ProbeFinding {
            label,
            target,
            outcome: ProbeOutcome::Indeterminate,
            reason: "the readiness probe panicked and could not complete".to_string(),
        },
    }
}

/// Probe an executable requirement: resolve it on `PATH`, then spawn it with its
/// benign probe args through the one chokepoint, time-bounded (ADR-0014 §3/§12).
///
/// - not found on `PATH` ⇒ **not-ready** (a determinate "absent");
/// - found but the benign run fails to spawn / times out ⇒ **indeterminate**
///   (could not determine — a present-but-unrunnable binary);
/// - found and the benign run completes (any exit status) ⇒ **ready** (it
///   resolved and is runnable — the lean per §12 is resolve + benign run, not an
///   exit-code assertion on `--version`).
fn probe_executable(
    program: &str,
    probe_args: &[String],
    process_groups: &Arc<ChildProcessGroups>,
) -> (ProbeOutcome, String) {
    if which_on_path(program).is_none() {
        return (
            ProbeOutcome::NotReady,
            format!("`{program}` was not found on PATH"),
        );
    }

    // Spawn the benign probe through the single chokepoint (no second spawn path),
    // unsandboxed (an empty stack), capturing its output so an unattended probe
    // never blocks on stdio. Time-bound the wait; a hang is killed + indeterminate.
    let spec = SpawnSpec::new(program)
        .args(probe_args.to_vec())
        .stdio(SpawnStdio::PipedCapture);
    match run_bounded(process_groups, &spec, PROBE_TIMEOUT) {
        Ok(stdout) => (ProbeOutcome::Ready, version_reason(&stdout)),
        Err(BoundedError::SpawnFailed(why)) => (
            ProbeOutcome::Indeterminate,
            format!("`{program}` is on PATH but could not be run: {why}"),
        ),
        Err(BoundedError::TimedOut) => (
            ProbeOutcome::Indeterminate,
            format!(
                "`{program}` did not respond to a benign probe within {}s",
                PROBE_TIMEOUT.as_secs()
            ),
        ),
    }
}

/// Probe a confinement requirement: compose the stack and ask the
/// platform-selected backend for a dry-run launch plan (ADR-0014 §7) — the
/// ADR-0011 §5 fail-closed check, **without spawning** the workload.
///
/// - a backend confines the composed policy ⇒ **ready**;
/// - no backend on this platform (the policy needs confinement) ⇒ **not-ready**
///   (the fail-closed condition, surfaced before a run);
/// - a backend **rejects** the policy ⇒ **not-ready** (it cannot confine *this*
///   policy here);
/// - the policy is malformed past load (composition errors) ⇒ **indeterminate**.
fn probe_confinable(
    stack: &SandboxStack,
    confiner: Option<&dyn Confiner>,
) -> (ProbeOutcome, String) {
    // No structural dirs at probe time: this is a capability dry-run, not a real spawn,
    // so there is no working dir to fold in. The run **context** is a stand-in
    // (`probe_context`, ADR-0014 §7) rather than empty: a `read_write
    // "@{run:scratch_dir}"` grant late-binds at composition, and the question here is
    // whether this host can confine this *shape* of policy — which needs *a* path, not
    // the run's path. It is never created; `doctor` writes nothing (ADR-0014 §4).
    let dirs = SpawnDirs::default().with_context(afkd_engine::run_ref::probe_context());
    let composed = match compose(stack, &dirs) {
        Ok(composed) => composed,
        Err(err) => {
            return (
                ProbeOutcome::Indeterminate,
                format!("the sandbox policy could not be composed: {err}"),
            )
        }
    };
    let Some(resolved) = composed else {
        // An empty stack composes to None ⇒ nothing to confine. A Confinable
        // requirement is only declared for a non-empty stack, so this is defensive;
        // treat "nothing to confine" as ready.
        return (
            ProbeOutcome::Ready,
            "no confinement needed for this policy".to_string(),
        );
    };
    match confiner {
        // A backend can produce a plan ⇒ it can confine this policy here.
        Some(confiner) => match confiner.confine(&resolved) {
            Ok(_plan) => (ProbeOutcome::Ready, ready_reason(stack)),
            Err(err) => (
                ProbeOutcome::NotReady,
                format!("the confinement backend cannot confine this policy here: {err}"),
            ),
        },
        // No backend on this platform, but the policy needs confinement: this is
        // the ADR-0011 §5 fail-closed condition, surfaced ahead of the run.
        None => (
            ProbeOutcome::NotReady,
            "no confinement backend on this host".to_string(),
        ),
    }
}

/// The reason a confinable probe reports when the backend confined the composed policy.
///
/// A policy that **named** a run path (`@{run:scratch_dir}`, …) was checked against the
/// stand-in context, not the run's own paths, and the row says so — that is the honest
/// limit of a dry run with no run behind it: the probe cannot tell the operator that the
/// *real* scratch path would be accepted. A policy that named none is unaffected and
/// keeps the plain wording.
///
/// "Did this policy name a run path" is asked **key-blind** of `afkd-sandbox`
/// ([`afkd_sandbox::names_run_path`]) — intent-key interpretation stays in that crate
/// (ADR-0011 §6), and this module neither reads `read_only`/`read_write` itself nor
/// matches the stand-in path back out of the composed grant.
fn ready_reason(stack: &SandboxStack) -> String {
    if afkd_sandbox::names_run_path(stack) {
        "confinable on this host (run paths checked against a stand-in)".to_string()
    } else {
        "confinable on this host".to_string()
    }
}

/// Probe a skill requirement: stat each candidate manifest **in order**, then fall
/// through to the declared bundled fact (ADR-0017 §5, ADR-0062 amendment) — the same
/// project → user → embed precedence the run resolves with. A stat only: no spawn,
/// no timeout ladder, and no knowledge of the embed or the manifest's name (the
/// declarer handed both over as data).
///
/// - a candidate manifest exists ⇒ **ready**, naming the path it resolved to;
/// - else the embed carries it ⇒ **ready**, provided by the bundled skills;
/// - else ⇒ **not-ready** (a determinate "resolves nowhere"), naming **every** tier
///   that was looked in, so the reader knows where to put the skill — or that the
///   name is simply a typo.
fn probe_skill(candidates: &[PathBuf], bundled: bool) -> (ProbeOutcome, String) {
    if let Some(hit) = candidates.iter().find(|c| c.exists()) {
        return (ProbeOutcome::Ready, format!("found at {}", hit.display()));
    }
    if bundled {
        return (
            ProbeOutcome::Ready,
            "provided by the bundled skills".to_string(),
        );
    }
    let mut tiers: Vec<String> = candidates.iter().map(|c| c.display().to_string()).collect();
    tiers.push("the bundled skills".to_string());
    (
        ProbeOutcome::NotReady,
        format!(
            "no SKILL.md in any skills root and not a bundled skill (looked in {})",
            tiers.join(", ")
        ),
    )
}

/// Turn a benign `--version` probe's stdout into the reason shown on a ready row:
/// the first non-empty line, trimmed (a tool's version banner). When stdout is
/// empty or whitespace — a tool that prints its version to stderr only, or nothing
/// at all — fall back to the plain word `runs` so a ready row is never blank and
/// never leaks the resolved path.
fn version_reason(stdout: &str) -> String {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(|| "runs".to_string(), str::to_string)
}

/// Why a bounded benign run did not complete cleanly.
enum BoundedError {
    /// The spawn itself failed (the binary is present but could not be executed).
    SpawnFailed(String),
    /// The run exceeded [`PROBE_TIMEOUT`] and was killed.
    TimedOut,
}

/// Spawn `spec` through the chokepoint and wait at most `timeout` (the probes pass
/// [`PROBE_TIMEOUT`]; a test passes less, to drive the timed-out branch quickly),
/// reaping it on a thread so the wait can be bounded; on timeout, kill the group
/// through the chokepoint's escalation and return [`BoundedError::TimedOut`].
///
/// Any exit status counts as "ran" (ADR-0014 §12: the lean is resolve + benign
/// run, not an exit-code assertion) — only a spawn failure or a timeout is a gap.
fn run_bounded(
    process_groups: &Arc<ChildProcessGroups>,
    spec: &SpawnSpec,
    timeout: Duration,
) -> Result<String, BoundedError> {
    let token = format!("doctor-probe-{}", std::process::id());
    let (child, pgid) = process_groups
        .spawn_in_group(&token, spec, &SandboxStack::default())
        .map_err(|e| BoundedError::SpawnFailed(e.to_string()))?;

    // Reap on a thread so the parent can bound the wait, draining stdout as we go so
    // the version banner comes back with the reaped status. A benign `--version`
    // call writes little, so the pipe buffer never fills before the brief run exits.
    let (tx, rx) = mpsc::channel();
    let reaper = thread::spawn(move || {
        let stdout = child
            .wait_with_output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
        let _ = tx.send(stdout);
    });

    let result = match rx.recv_timeout(timeout) {
        // The child exited within the budget — any received value counts as "ran";
        // an inner wait error yields empty stdout (the `runs` fallback), the same
        // leniency as before.
        Ok(stdout) => Ok(stdout.unwrap_or_default()),
        // It hung: kill its group through the chokepoint's escalation (the same
        // single kill path a deadline uses) so the reaper unblocks and the probe
        // returns promptly rather than stalling the command.
        Err(_) => {
            use afkd_engine::process::ProcessGroups;
            process_groups.kill_group(&token);
            Err(BoundedError::TimedOut)
        }
    };
    let _ = reaper.join();
    process_groups.deregister(pgid);
    result
}

/// Look up `program` on `PATH`, returning the first executable match — a minimal,
/// dependency-free `which`, shared by the executable probe and the confinement
/// wiring's own backend probe. OS-touching, so it lives here on the system side,
/// never in the engine declaration.
pub fn which_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(program);
        is_executable_file(&candidate).then_some(candidate)
    })
}

/// Whether `path` is a regular file the current user may execute (`+x`). A best
/// guess sufficient for a `PATH` probe; the spawn is the real test.
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::sandbox::{ConfinementError, LaunchPlan};
    use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::ResolvedPolicy;

    /// A single-element stack setting `network none` — composes to a real policy.
    fn sandboxed_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("none".into())),
                block: None,
            },
        ]))])
    }

    /// A single-element stack whose **sole** `read_write` line names the run scratch
    /// dir — the bind every lowered sandbox carries (lang-v2 §10.1), and the one `doctor`
    /// could not compose. `read_only` carries a *composite* deferred
    /// path (a subdir of the same ref) beside a literal, so the substitution is exercised
    /// where the reference is only part of the string.
    fn scratch_dir_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 2,
                value: Some(SettingsValue::Scalar("none".into())),
                block: None,
            },
            SettingsEntry {
                key: "read_write".into(),
                line: 3,
                value: Some(SettingsValue::Scalar("@{run:scratch_dir}".into())),
                block: None,
            },
            SettingsEntry {
                key: "read_only".into(),
                line: 4,
                value: Some(SettingsValue::List(vec![
                    "/srv/repo".into(),
                    "@{run:scratch_dir}/plugins".into(),
                ])),
                block: None,
            },
        ]))])
    }

    /// A confiner that always confines (the "backend available + works" case).
    struct AlwaysConfines;
    impl Confiner for AlwaysConfines {
        fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            Ok(LaunchPlan::identity())
        }
    }

    /// A confiner that always rejects (the "backend present but can't confine
    /// THIS policy here" case).
    struct AlwaysRejects;
    impl Confiner for AlwaysRejects {
        fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            Err(ConfinementError::new("cannot honor on this platform"))
        }
    }

    /// A confiner that confines and **records** the policy it was handed, so a test can
    /// assert what the backend was actually asked about.
    #[derive(Default)]
    struct CapturingConfiner {
        seen: std::sync::Mutex<Option<ResolvedPolicy>>,
    }
    impl Confiner for CapturingConfiner {
        fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            *self.seen.lock().expect("capture lock") = Some(policy.clone());
            Ok(LaunchPlan::identity())
        }
    }

    fn exe(program: &str, args: &[&str]) -> HostRequirement {
        HostRequirement::Executable {
            program: program.to_string(),
            probe_args: args.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn confinable(name: &str, stack: SandboxStack) -> HostRequirement {
        HostRequirement::Confinable {
            name: name.to_string(),
            stack,
        }
    }

    fn skill(name: &str, candidates: &[PathBuf], bundled: bool) -> HostRequirement {
        HostRequirement::Skill {
            name: name.to_string(),
            candidates: candidates.to_vec(),
            bundled,
        }
    }

    /// Plant a real `<root>/<name>/SKILL.md` under `dir` and return its path — the
    /// probe stats the actual filesystem, so its fixtures are real files.
    fn plant_skill(dir: &std::path::Path, name: &str) -> PathBuf {
        let manifest = dir.join(name).join("SKILL.md");
        std::fs::create_dir_all(manifest.parent().expect("parent")).expect("skill dir");
        std::fs::write(&manifest, "---\nname: planted\n---\n").expect("write SKILL.md");
        manifest
    }

    #[test]
    fn a_skill_in_a_physical_root_is_ready_at_the_first_hit() {
        // Precedence: the candidates are walked IN ORDER and the first existing
        // manifest resolves, so a project root shadows a user one — the same
        // project → user precedence the run resolves with. Driven over a namespaced
        // name, planted in BOTH roots so the order is what decides.
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        let user = tmp.path().join("user");
        let hit = plant_skill(&project, "kanban/commenting");
        let shadowed = plant_skill(&user, "kanban/commenting");
        let report = probe_host(
            &[skill("kanban/commenting", &[hit.clone(), shadowed], false)],
            None,
            &ChildProcessGroups::new(),
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
        assert_eq!(report.findings[0].label, "skill");
        assert_eq!(
            report.findings[0].target.as_deref(),
            Some("kanban/commenting"),
            "the row names the skill so several checks are told apart",
        );
        assert_eq!(
            report.findings[0].reason,
            format!("found at {}", hit.display())
        );
        assert!(report.is_ready());
    }

    #[test]
    fn a_skill_only_the_embed_carries_is_ready() {
        // Every physical root misses but the declarer answered `bundled: true` (the
        // compiled-in embed is the lowest-precedence virtual root) ⇒ ready, without
        // this crate ever learning what the embed is.
        let tmp = tempfile::tempdir().expect("tempdir");
        let report = probe_host(
            &[skill(
                "kanban",
                &[tmp.path().join(".afkd/skills/kanban/SKILL.md")],
                true,
            )],
            None,
            &ChildProcessGroups::new(),
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
        assert_eq!(report.findings[0].reason, "provided by the bundled skills");
    }

    #[test]
    fn a_skill_that_resolves_nowhere_is_not_ready_and_names_every_tier() {
        // The live case: a namespaced near-miss (`kanban/commenting`) present in no
        // root and not bundled. A determinate no — and the reason names ALL THREE
        // tiers that were looked in, so the reader knows where to put the skill
        // rather than writing the same typo again.
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp
            .path()
            .join("repo/.afkd/skills/kanban/commenting/SKILL.md");
        let user = tmp
            .path()
            .join("home/.afkd/skills/kanban/commenting/SKILL.md");
        let report = probe_host(
            &[skill(
                "kanban/commenting",
                &[project.clone(), user.clone()],
                false,
            )],
            None,
            &ChildProcessGroups::new(),
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
        assert!(!report.is_ready());
        let reason = &report.findings[0].reason;
        assert!(reason.contains(&project.display().to_string()), "{reason}");
        assert!(reason.contains(&user.display().to_string()), "{reason}");
        assert!(reason.contains("the bundled skills"), "{reason}");
    }

    #[test]
    fn outcome_gate_only_ready_passes() {
        assert!(ProbeOutcome::Ready.is_ready());
        assert!(!ProbeOutcome::NotReady.is_ready());
        assert!(!ProbeOutcome::Indeterminate.is_ready());
    }

    #[test]
    fn an_empty_report_is_vacuously_ready() {
        let report = probe_host(&[], None, &ChildProcessGroups::new());
        assert!(report.is_ready());
        assert!(report.findings.is_empty());
    }

    #[test]
    fn a_resolvable_runnable_executable_is_ready() {
        // `true` is ubiquitous and exits 0 immediately — resolve + benign run.
        let pg = ChildProcessGroups::new();
        let report = probe_host(&[exe("true", &[])], None, &pg);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
        assert_eq!(report.findings[0].label, "true");
        assert!(report.is_ready());
    }

    #[test]
    fn a_runnable_but_failing_exit_is_still_ready() {
        // `false` exits non-zero, but it RESOLVED and RAN — the lean is resolve +
        // benign run, not an exit-code assertion (ADR-0014 §12).
        let pg = ChildProcessGroups::new();
        let report = probe_host(&[exe("false", &[])], None, &pg);
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
    }

    #[test]
    fn a_missing_executable_is_not_ready() {
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[exe("definitely-not-a-real-binary-xyz", &["--version"])],
            None,
            &pg,
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
        assert!(report.findings[0].reason.contains("not found on PATH"));
        assert!(!report.is_ready());
    }

    #[test]
    fn bounded_run_returns_ok_for_a_fast_benign_run() {
        // The default-timeout path: a fast benign run completes within budget.
        let pg = ChildProcessGroups::new();
        let spec = SpawnSpec::new("true").stdio(SpawnStdio::PipedCapture);
        assert!(run_bounded(&pg, &spec, PROBE_TIMEOUT).is_ok());
    }

    #[test]
    fn bounded_run_reports_spawn_failure_for_a_missing_program() {
        // A spawn that cannot start (nonexistent program) is a SpawnFailed gap,
        // which a present-but-unrunnable executable maps to indeterminate.
        let pg = ChildProcessGroups::new();
        let bad =
            SpawnSpec::new("definitely-not-a-real-binary-xyz").stdio(SpawnStdio::PipedCapture);
        assert!(matches!(
            run_bounded(&pg, &bad, PROBE_TIMEOUT),
            Err(BoundedError::SpawnFailed(_))
        ));
    }

    #[test]
    fn bounded_run_kills_and_times_out_a_hung_probe() {
        // A probe that hangs past the (here tiny) timeout is killed through the
        // chokepoint's group escalation and reported TimedOut — the time-bound
        // (ADR-0014 §6). Driven with an explicit short timeout so the test is fast.
        let pg = ChildProcessGroups::new();
        let spec = SpawnSpec::new("sleep")
            .arg("30")
            .stdio(SpawnStdio::PipedCapture);
        let started = std::time::Instant::now();
        let result = run_bounded(&pg, &spec, Duration::from_millis(200));
        assert!(matches!(result, Err(BoundedError::TimedOut)));
        // It returned promptly (killed), not after the full sleep.
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_present_but_unrunnable_executable_is_indeterminate() {
        // A file that resolves on PATH (mode +x) but is NOT a valid program:
        // garbage bytes with no shebang exec with ENOEXEC, so the benign spawn
        // fails — the present-but-unrunnable not-ready case mapped to indeterminate
        // (could not determine), exactly the §12 case worth catching. Planted
        // through the same `probe_stub` fixture every other resolve-then-run case
        // uses, so what this test *proves* is the outcome mapping and not its own
        // copy of the PATH-prepend/restore dance.
        let finding = probe_stub("afkd-broken-probe", "\x7fnot a real binary");
        assert_eq!(finding.outcome, ProbeOutcome::Indeterminate);
        assert!(finding.reason.contains("could not be run"), "{finding:?}");
    }

    /// Serialises the tests that mutate the process-wide `PATH`: cargo runs tests
    /// as threads in one process, so an unguarded overlap stomps each other's PATH.
    static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Plant a `+x` shell stub `prog` in a fresh temp dir, prepend that dir to
    /// `PATH`, probe `prog --version`, then restore `PATH` — the resolve-then-run
    /// path exercised end to end against a script whose output we control. Returns
    /// the sole finding.
    fn probe_stub(prog: &str, script: &str) -> ProbeFinding {
        use std::os::unix::fs::PermissionsExt;
        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join(prog);
        std::fs::write(&file, script).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let old_path = std::env::var_os("PATH");
        let new_path = match &old_path {
            Some(p) => {
                let mut paths = vec![dir.path().to_path_buf()];
                paths.extend(std::env::split_paths(p));
                std::env::join_paths(paths).unwrap()
            }
            None => dir.path().as_os_str().to_os_string(),
        };
        // SAFETY: single-threaded test mutation of PATH, restored below.
        std::env::set_var("PATH", &new_path);
        let pg = ChildProcessGroups::new();
        let mut report = probe_host(&[exe(prog, &["--version"])], None, &pg);
        match old_path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
        report.findings.remove(0)
    }

    #[test]
    fn a_ready_executable_reason_is_its_version_not_the_path() {
        // A stub whose `--version` prints a known banner: the ready reason is that
        // version, never the resolved path nor the old "runnable" wording.
        let finding = probe_stub("afkd-versioned-probe", "#!/bin/sh\necho 'stubtool 9.9.9'\n");
        assert_eq!(finding.outcome, ProbeOutcome::Ready);
        assert_eq!(finding.reason, "stubtool 9.9.9");
        assert!(!finding.reason.contains("resolved at"));
        assert!(!finding.reason.contains("runnable"));
        assert!(!finding.reason.contains('/'));
    }

    #[test]
    fn a_version_only_on_stderr_or_empty_falls_back_to_runs() {
        // stdout is empty (version to stderr only) — a ready row must still read
        // sensibly, never blank and never a path: the plain `runs` fallback.
        let finding = probe_stub(
            "afkd-stderr-probe",
            "#!/bin/sh\necho 'stubtool 9.9.9' >&2\nexit 0\n",
        );
        assert_eq!(finding.outcome, ProbeOutcome::Ready);
        assert_eq!(finding.reason, "runs");
    }

    #[test]
    fn version_reason_takes_the_first_non_empty_trimmed_line() {
        assert_eq!(version_reason("git version 2.43.0\n"), "git version 2.43.0");
        assert_eq!(
            version_reason("\n  \n  claude 2.1.4  \nignored second line\n"),
            "claude 2.1.4"
        );
    }

    #[test]
    fn version_reason_falls_back_to_runs_when_empty_or_blank() {
        assert_eq!(version_reason(""), "runs");
        assert_eq!(version_reason("   \n\t\n"), "runs");
    }

    #[test]
    fn confinable_ready_when_a_backend_confines() {
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("repo-only", sandboxed_stack())],
            Some(&AlwaysConfines),
            &pg,
        );
        assert_eq!(report.findings[0].label, "sandbox");
        // The confinable finding carries its policy name as the target.
        assert_eq!(report.findings[0].target.as_deref(), Some("repo-only"));
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
        assert!(report.is_ready());
    }

    #[test]
    fn confinable_not_ready_when_no_backend() {
        let pg = ChildProcessGroups::new();
        let report = probe_host(&[confinable("repo-only", sandboxed_stack())], None, &pg);
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
        assert_eq!(report.findings[0].target.as_deref(), Some("repo-only"));
        assert!(report.findings[0].reason.contains("no confinement backend"));
        assert!(!report.is_ready());
    }

    #[test]
    fn confinable_not_ready_when_backend_rejects() {
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("repo-only", sandboxed_stack())],
            Some(&AlwaysRejects),
            &pg,
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
        assert!(report.findings[0].reason.contains("cannot confine"));
    }

    #[test]
    fn confinable_ready_when_the_stack_is_empty() {
        // An empty stack composes to `None` — nothing to confine — so the probe is
        // vacuously ready, independent of whether a backend is present. Defensive:
        // a Confinable requirement is normally only declared for a non-empty stack.
        let pg = ChildProcessGroups::new();
        let report = probe_host(&[confinable("repo-only", SandboxStack(vec![]))], None, &pg);
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
        assert!(report.findings[0].reason.contains("no confinement needed"));
        assert!(report.is_ready());
    }

    #[test]
    fn confinable_ready_when_the_policy_names_the_run_scratch_dir() {
        // The regression: composing a dry run with no context at all made every sandbox
        // whose `read_write` names the run scratch dir fail its probe. With the stand-in
        // context the deferred path binds and the backend is asked the real question.
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("scratch", scratch_dir_stack())],
            Some(&AlwaysConfines),
            &pg,
        );
        assert_eq!(
            report.findings[0].outcome,
            ProbeOutcome::Ready,
            "a named scratch dir must not fail the probe: {}",
            report.findings[0].reason
        );
        assert!(report.is_ready());
    }

    #[test]
    fn confinable_not_ready_when_the_backend_rejects_a_run_path_policy() {
        // The stand-in must not mask a rejecting backend: the same stack against a
        // backend that cannot honor it here is still not-ready.
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("scratch", scratch_dir_stack())],
            Some(&AlwaysRejects),
            &pg,
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
        assert!(report.findings[0].reason.contains("cannot confine"));
        assert!(!report.is_ready());
    }

    #[test]
    fn the_probed_policy_carries_the_substituted_stand_in_path() {
        // The probe must not quietly drop the line it could not resolve: the backend is
        // asked about a grant that still CONTAINS every declared path, each with the mode
        // the meet produced, and the deferred ones resolved to the stand-in.
        let confiner = CapturingConfiner::default();
        let pg = ChildProcessGroups::new();
        probe_host(
            &[confinable("scratch", scratch_dir_stack())],
            Some(&confiner),
            &pg,
        );
        let seen = confiner
            .seen
            .lock()
            .expect("capture lock")
            .clone()
            .expect("the backend was asked about a policy");
        let context = afkd_engine::run_ref::probe_context();
        let stand_in = PathBuf::from(context.get("scratch_dir").expect("a bound scratch dir"));
        assert_eq!(
            seen.fs,
            vec![
                (PathBuf::from("/srv/repo"), afkd_sandbox::FsMode::ReadOnly),
                (stand_in.clone(), afkd_sandbox::FsMode::ReadWrite),
                (stand_in.join("plugins"), afkd_sandbox::FsMode::ReadOnly),
            ],
            "every declared path survives, with its composed mode, at the stand-in"
        );
        assert!(
            !seen
                .fs
                .iter()
                .any(|(path, _)| path.to_string_lossy().contains("@{run:")),
            "no path is left literal: {:?}",
            seen.fs
        );
    }

    #[test]
    fn a_run_path_policy_discloses_the_stand_in_on_its_row() {
        // The disclosure is the honest limit of the check — a dry run cannot say the
        // REAL scratch path would be accepted — so only a policy that named a run path
        // says so.
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("scratch", scratch_dir_stack())],
            Some(&AlwaysConfines),
            &pg,
        );
        assert_eq!(
            report.findings[0].reason,
            "confinable on this host (run paths checked against a stand-in)"
        );
    }

    #[test]
    fn a_literal_policy_row_reads_exactly_as_before() {
        // A policy naming no run path is untouched by this change — byte-for-byte
        // today's wording, no parenthetical.
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("repo-only", sandboxed_stack())],
            Some(&AlwaysConfines),
            &pg,
        );
        assert_eq!(report.findings[0].reason, "confinable on this host");
    }

    #[test]
    fn confinable_indeterminate_when_policy_is_malformed() {
        // A stack that composes-errors (an unknown intent key slipped past load)
        // is indeterminate — the probe could not determine confinability.
        let bad = SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "bogus_key".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("x".into())),
                block: None,
            },
        ]))]);
        let pg = ChildProcessGroups::new();
        let report = probe_host(&[confinable("repo-only", bad)], Some(&AlwaysConfines), &pg);
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Indeterminate);
    }

    #[test]
    fn collect_all_reports_every_gap_in_one_pass() {
        // A mixed batch: one ready, one missing tool, one unconfinable policy —
        // all three findings present, in declaration order, none short-circuited.
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[
                exe("true", &[]),
                exe("definitely-not-a-real-binary-xyz", &[]),
                confinable("repo-only", sandboxed_stack()),
            ],
            None,
            &pg,
        );
        assert_eq!(report.findings.len(), 3);
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Ready);
        assert_eq!(report.findings[1].outcome, ProbeOutcome::NotReady);
        assert_eq!(report.findings[2].outcome, ProbeOutcome::NotReady);
        // Executable findings carry no target; the sandbox finding names its policy.
        assert_eq!(report.findings[0].target, None);
        assert_eq!(report.findings[1].target, None);
        assert_eq!(report.findings[2].target.as_deref(), Some("repo-only"));
        assert!(!report.is_ready());
    }

    #[test]
    fn a_panicking_probe_is_caught_as_indeterminate() {
        // Fault isolation: a confiner that panics is caught and turned into a clean
        // indeterminate finding — never an uncaught panic (ADR-0014 §6).
        struct Panics;
        impl Confiner for Panics {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                panic!("probe blew up");
            }
        }
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[confinable("repo-only", sandboxed_stack())],
            Some(&Panics),
            &pg,
        );
        assert_eq!(report.findings[0].outcome, ProbeOutcome::Indeterminate);
        // A caught panic still carries the target it was probing.
        assert_eq!(report.findings[0].target.as_deref(), Some("repo-only"));
        assert!(report.findings[0].reason.contains("panicked"));
    }

    #[test]
    fn which_finds_a_ubiquitous_program() {
        assert!(which_on_path("sh").is_some());
        assert!(which_on_path("definitely-not-a-real-binary-xyz").is_none());
    }

    #[test]
    fn is_executable_file_requires_a_regular_file_with_the_x_bit() {
        // The `PATH` probe's actual predicate. `which_finds_a_ubiquitous_program` only
        // reaches the absent arm (`metadata` errors), so a probe that accepted *any*
        // existing entry passed it — these are the entries that tell the two apart. Asserted
        // on the helper rather than through `which_on_path` because reaching it that way
        // means mutating the process-wide `PATH`, which no parallel test may do.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();

        // Present but not executable: the `mode & 0o111` conjunct is the only rejector.
        let plain = dir.path().join("bwrap");
        std::fs::write(&plain, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&plain), "a 0644 file is not a match");
        // The same file, `+x` for the owner: a match.
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o744)).unwrap();
        assert!(is_executable_file(&plain), "a 0744 file is a match");

        // A *directory* named like the tool is the adversarial entry: 0755 satisfies
        // `mode & 0o111`, so only the `is_file()` conjunct rejects it.
        let subdir = dir.path().join("dir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(
            !is_executable_file(&subdir),
            "an executable *directory* is not a match",
        );

        // A dangling symlink: `metadata` follows the link, so this lands on the `Err` arm.
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("absent"), &dangling).unwrap();
        assert!(
            !is_executable_file(&dangling),
            "a dangling symlink is not a match",
        );
    }
}
