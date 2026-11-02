//! The host-readiness probe executor (ADR-0014): the OS-touching half of the readiness
//! seam, turning declared [`HostRequirement`]s into verdicts against the real host for
//! `doctor`. Every probe is time-bounded, fault-isolated and collected, so a hung or
//! panicking probe is reported indeterminate and never sinks the others; indeterminate
//! fails the gate, since a gate cannot certify what it could not check. An executable
//! probe spawns through the one chokepoint; a confinable probe spawns nothing, asking the
//! backend for a dry-run plan against a stand-in run context.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use afkd_engine::readiness::HostRequirement;
use afkd_engine::sandbox::{SandboxStack, SpawnDirs};
use afkd_lang::format_size;
use afkd_sandbox::{compose, Confiner};

use crate::cgroup::{MemoryCeilings, UncappedCause};
use crate::subprocess::{ChildProcessGroups, SpawnSpec, SpawnStdio};

/// How long a spawning probe may run before it is killed and reported indeterminate.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the host satisfied one probe. The gate collapses the three to two, but the
/// distinction is kept so the report can say why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The tool resolved and ran, or the backend can confine the policy here.
    Ready,
    /// A determinate no: the tool is absent or unrunnable, or nothing can confine here.
    NotReady,
    /// The probe itself could not run; fails the gate, worded apart from `NotReady`.
    Indeterminate,
}

impl ProbeOutcome {
    /// Whether this outcome passes the readiness gate: only [`ProbeOutcome::Ready`].
    #[must_use]
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// One probed requirement: a short label, its [`ProbeOutcome`], and a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFinding {
    /// A short label naming the kind of probe: the program name, `sandbox` or `skill`.
    pub label: String,
    /// The specific target, when the label is not already the identity: a sandbox's or a
    /// skill's name, which names its row.
    pub target: Option<String>,
    /// Whether the host satisfied it.
    pub outcome: ProbeOutcome,
    /// The success detail for a ready probe, or the gap for any other.
    pub reason: String,
}

/// The host-readiness verdict: one [`ProbeFinding`] per probe, in declaration order; the
/// caller maps it to the exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadinessReport {
    /// One finding per probed requirement, in the order they were gathered.
    pub findings: Vec<ProbeFinding>,
}

impl ReadinessReport {
    /// Whether every probe passed the gate; an empty report is vacuously ready.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.findings.iter().all(|f| f.outcome.is_ready())
    }
}

/// Probes the real host for every gathered [`HostRequirement`], collecting all findings.
/// `confiner` is the platform's backend, if any, for a confinable probe;
/// `process_groups` is the spawn chokepoint an executable probe spawns through, and its
/// memory ceilings are what a sandbox's ceiling is judged against.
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

/// Probes one requirement, catching any panic into a clean indeterminate finding.
fn probe_one(
    req: &HostRequirement,
    confiner: Option<&dyn Confiner>,
    process_groups: &Arc<ChildProcessGroups>,
) -> ProbeFinding {
    // The target names a sandbox or skill row; an executable's label is its identity.
    let (label, target) = match req {
        HostRequirement::Executable { program, .. } => (program.clone(), None),
        HostRequirement::Confinable { name, .. } => ("sandbox".to_owned(), Some(name.clone())),
        HostRequirement::Skill { name, .. } => ("skill".to_owned(), Some(name.clone())),
    };
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match req {
        HostRequirement::Executable {
            program,
            probe_args,
        } => probe_executable(program, probe_args, process_groups),
        HostRequirement::Confinable { stack, .. } => {
            probe_confinable(stack, confiner, process_groups.ceilings())
        }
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
        // Robustness is reporting cleanly, not passing leniently.
        Err(_) => ProbeFinding {
            label,
            target,
            outcome: ProbeOutcome::Indeterminate,
            reason: "the readiness probe panicked and could not complete".to_owned(),
        },
    }
}

/// Probes an executable: resolves it on `PATH`, then runs its benign probe args through the
/// chokepoint. Absent is not-ready; a run that fails to spawn or times out is
/// indeterminate; a run that completes, with any exit status, is ready.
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

    // Unsandboxed, its output captured so an unattended probe never blocks on stdio.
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

/// Probes a confinement requirement: composes the stack and asks the backend for a dry-run
/// plan, without spawning. A plan is ready; no backend or a rejection is not-ready; a
/// policy malformed past load is indeterminate. A memory or swap ceiling is judged first,
/// as the spawn refuses it first: not-ready where this host cannot make cgroups, and
/// indeterminate where this process cannot tell.
fn probe_confinable(
    stack: &SandboxStack,
    confiner: Option<&dyn Confiner>,
    ceilings: &MemoryCeilings,
) -> (ProbeOutcome, String) {
    // No structural dirs: nothing spawns. The run context is a stand-in, since the
    // question is whether this host can confine this shape of policy; it is never
    // created.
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
        // Defensive: a confinable requirement is declared only for a non-empty stack.
        return (
            ProbeOutcome::Ready,
            "no confinement needed for this policy".to_owned(),
        );
    };
    let capped = match (ceilings, resolved.memory, resolved.swap) {
        (_, None, None) => String::new(),
        (MemoryCeilings::Uncapped { reason, cause }, ..) => {
            return match cause {
                UncappedCause::Host => (
                    ProbeOutcome::NotReady,
                    format!("sets a memory ceiling, but afkd cannot make cgroups here: {reason}"),
                ),
                UncappedCause::Unmanaged => (
                    ProbeOutcome::Indeterminate,
                    "sets a memory ceiling; only a daemon its service unit starts with \
                     --managed makes cgroups, so this pass cannot tell — `afkd @host doctor` \
                     asks the running daemon"
                        .to_owned(),
                ),
            }
        }
        (MemoryCeilings::Capped(tree), memory, swap) => {
            let default = tree.default_ceiling();
            format!(
                ", memory capped at {} and swap at {}",
                format_size(memory.unwrap_or(default.memory)),
                format_size(swap.unwrap_or(default.swap))
            )
        }
    };
    match confiner {
        Some(confiner) => match confiner.confine(&resolved) {
            Ok(_plan) => (
                ProbeOutcome::Ready,
                format!("{}{capped}", ready_reason(stack)),
            ),
            Err(err) => (
                ProbeOutcome::NotReady,
                format!("the confinement backend cannot confine this policy here: {err}"),
            ),
        },
        // The fail-closed condition, surfaced ahead of the run.
        None => (
            ProbeOutcome::NotReady,
            "no confinement backend on this host".to_owned(),
        ),
    }
}

/// The `memory` row every report ends with: what runs are capped with, or why they are
/// not. Always ready, since an uncapped default never stops work; only an explicit
/// ceiling fails, on its own sandbox's row.
pub fn memory_finding(ceilings: &MemoryCeilings) -> ProbeFinding {
    ProbeFinding {
        label: "memory".to_owned(),
        target: None,
        outcome: ProbeOutcome::Ready,
        reason: ceilings.describe(),
    }
}

/// The reason a confinable probe reports when the backend confined the policy. A policy
/// that named a run path was checked against the stand-in, and the row says so, since a
/// dry run cannot vouch for the real scratch path. Whether it named one is asked of
/// `afkd-sandbox`, which alone interprets intent keys.
fn ready_reason(stack: &SandboxStack) -> String {
    if afkd_sandbox::names_run_path(stack) {
        "confinable on this host (run paths checked against a stand-in)".to_owned()
    } else {
        "confinable on this host".to_owned()
    }
}

/// Probes a skill: stats each candidate manifest in order, then the declared bundled fact,
/// the precedence a run resolves with. A stat only. Not-ready names every place looked
/// in, so the reader knows where to put the skill, or sees a typo.
fn probe_skill(candidates: &[PathBuf], bundled: bool) -> (ProbeOutcome, String) {
    if let Some(hit) = candidates.iter().find(|c| c.exists()) {
        return (ProbeOutcome::Ready, format!("found at {}", hit.display()));
    }
    if bundled {
        return (
            ProbeOutcome::Ready,
            "provided by the bundled skills".to_owned(),
        );
    }
    let mut tiers: Vec<String> = candidates.iter().map(|c| c.display().to_string()).collect();
    tiers.push("the bundled skills".to_owned());
    (
        ProbeOutcome::NotReady,
        format!(
            "no SKILL.md in any skills root and not a bundled skill (looked in {})",
            tiers.join(", ")
        ),
    )
}

/// The reason on a ready executable row: the first non-empty stdout line, or `runs` for a
/// tool that prints nothing there, so a row is never blank and never leaks the path.
fn version_reason(stdout: &str) -> String {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(|| "runs".to_owned(), str::to_owned)
}

/// Why a bounded benign run did not complete cleanly.
enum BoundedError {
    /// The spawn itself failed (the binary is present but could not be executed).
    SpawnFailed(String),
    /// The run exceeded [`PROBE_TIMEOUT`] and was killed.
    TimedOut,
}

/// Spawns `spec` through the chokepoint and waits at most `timeout`, reaping on a thread so
/// the wait is bounded; a hang is killed through the chokepoint's escalation. Any exit
/// status counts as ran.
fn run_bounded(
    process_groups: &Arc<ChildProcessGroups>,
    spec: &SpawnSpec,
    timeout: Duration,
) -> Result<String, BoundedError> {
    let token = format!("doctor-probe-{}", std::process::id());
    let (child, pgid) = process_groups
        .spawn_in_group(&token, spec, &SandboxStack::default())
        .map_err(|e| BoundedError::SpawnFailed(e.to_string()))?;

    // Drain stdout while reaping; a version banner is small, so the pipe never fills.
    let (tx, rx) = mpsc::channel();
    let reaper = thread::spawn(move || {
        let stdout = child
            .wait_with_output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
        let _ = tx.send(stdout);
    });

    // Any received value counts as ran; a wait error yields empty stdout.
    let result = if let Ok(stdout) = rx.recv_timeout(timeout) {
        Ok(stdout.unwrap_or_default())
    } else {
        // It hung: kill its group so the reaper unblocks and the probe returns promptly.
        use afkd_engine::process::ProcessGroups;
        process_groups.kill_group(&token);
        Err(BoundedError::TimedOut)
    };
    let _ = reaper.join();
    process_groups.deregister(pgid);
    result
}

/// Looks up `program` on `PATH`, the first executable match: a minimal `which`.
#[must_use]
pub fn which_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(program);
        is_executable_file(&candidate).then_some(candidate)
    })
}

/// Whether `path` is a regular file the current user may execute (`+x`). A best
/// guess sufficient for a `PATH` probe; the spawn is the real test.
pub(crate) fn is_executable_file(path: &std::path::Path) -> bool {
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
    use std::sync::PoisonError;

    /// A single-element stack setting `network off` — composes to a real policy.
    fn sandboxed_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("off".into())),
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
                value: Some(SettingsValue::Scalar("off".into())),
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
            program: program.to_owned(),
            probe_args: args.iter().map(ToString::to_string).collect(),
        }
    }

    fn confinable(name: &str, stack: SandboxStack) -> HostRequirement {
        HostRequirement::Confinable {
            name: name.to_owned(),
            stack,
        }
    }

    fn skill(name: &str, candidates: &[PathBuf], bundled: bool) -> HostRequirement {
        HostRequirement::Skill {
            name: name.to_owned(),
            candidates: candidates.to_vec(),
            bundled,
        }
    }

    /// Plants a real `<root>/<name>/SKILL.md` under `dir` and returns its path — the
    /// probe stats the actual filesystem, so its fixtures are real files.
    fn plant_skill(dir: &std::path::Path, name: &str) -> PathBuf {
        let manifest = dir.join(name).join("SKILL.md");
        std::fs::create_dir_all(manifest.parent().expect("parent")).expect("skill dir");
        std::fs::write(&manifest, "---\nname: planted\n---\n").expect("write SKILL.md");
        manifest
    }

    /// How a finding's reason reads: exactly, or containing each fragment.
    enum Reason {
        Is(String),
        Has(Vec<String>),
    }

    #[test]
    fn each_requirement_probes_to_its_finding() {
        use ProbeOutcome::{Indeterminate, NotReady, Ready};
        use Reason::{Has, Is};
        // (requirement, the installed backend, outcome, label, target, reason).
        type Case<'a> = (
            HostRequirement,
            Option<&'a dyn Confiner>,
            ProbeOutcome,
            &'a str,
            Option<&'a str>,
            Reason,
        );
        /// A confiner that panics: caught and turned into a clean finding, never an
        /// uncaught panic (ADR-0014 §6).
        struct Panics;
        impl Confiner for Panics {
            fn confine(&self, _policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                panic!("probe blew up");
            }
        }
        let has = |fragments: &[&str]| Has(fragments.iter().map(ToString::to_string).collect());
        // Skill precedence: the candidates are walked IN ORDER and the first existing
        // manifest resolves, so a project root shadows a user one. Planted in BOTH, over
        // a namespaced name, so the order is what decides.
        let tmp = tempfile::tempdir().expect("tempdir");
        let hit = plant_skill(&tmp.path().join("project"), "kanban/commenting");
        let shadowed = plant_skill(&tmp.path().join("user"), "kanban/commenting");
        let project = tmp
            .path()
            .join("repo/.afkd/skills/kanban/commenting/SKILL.md");
        let user = tmp
            .path()
            .join("home/.afkd/skills/kanban/commenting/SKILL.md");
        let malformed = SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "bogus_key".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("x".into())),
                block: None,
            },
        ]))]);
        let skill_row =
            |candidates: &[PathBuf], bundled| skill("kanban/commenting", candidates, bundled);
        let cases: Vec<Case<'_>> = vec![
            (
                skill_row(&[hit.clone(), shadowed], false),
                None,
                Ready,
                "skill",
                Some("kanban/commenting"),
                Is(format!("found at {}", hit.display())),
            ),
            // Every physical root misses but the compiled-in embed (the lowest virtual
            // root) carries it — without this crate learning what the embed is.
            (
                skill_row(std::slice::from_ref(&project), true),
                None,
                Ready,
                "skill",
                Some("kanban/commenting"),
                Is("provided by the bundled skills".into()),
            ),
            // A near-miss present nowhere: the reason names every tier looked in, so
            // the reader knows where to put the skill.
            (
                skill_row(&[project.clone(), user.clone()], false),
                None,
                NotReady,
                "skill",
                Some("kanban/commenting"),
                has(&[
                    &project.display().to_string(),
                    &user.display().to_string(),
                    "the bundled skills",
                ]),
            ),
            (
                exe("true", &[]),
                None,
                Ready,
                "true",
                None,
                Is("runs".into()),
            ),
            // `false` RESOLVED and RAN: the lean is resolve + benign run, not an
            // exit-code assertion (ADR-0014 §12).
            (
                exe("false", &[]),
                None,
                Ready,
                "false",
                None,
                Is("runs".into()),
            ),
            (
                exe("definitely-not-a-real-binary-xyz", &["--version"]),
                None,
                NotReady,
                "definitely-not-a-real-binary-xyz",
                None,
                has(&["not found on PATH"]),
            ),
            (
                confinable("repo-only", sandboxed_stack()),
                Some(&AlwaysConfines),
                Ready,
                "sandbox",
                Some("repo-only"),
                Is("confinable on this host".into()),
            ),
            (
                confinable("repo-only", sandboxed_stack()),
                None,
                NotReady,
                "sandbox",
                Some("repo-only"),
                Is("no confinement backend on this host".into()),
            ),
            (
                confinable("repo-only", sandboxed_stack()),
                Some(&AlwaysRejects),
                NotReady,
                "sandbox",
                Some("repo-only"),
                has(&["cannot confine"]),
            ),
            // An empty stack composes to `None`, nothing to confine, backend or not.
            (
                confinable("repo-only", SandboxStack(vec![])),
                None,
                Ready,
                "sandbox",
                Some("repo-only"),
                Is("no confinement needed for this policy".into()),
            ),
            // A policy naming the run scratch dir composes against a stand-in context —
            // and says so, the honest limit of a dry run — but the stand-in does not
            // mask a rejecting backend.
            (
                confinable("scratch", scratch_dir_stack()),
                Some(&AlwaysConfines),
                Ready,
                "sandbox",
                Some("scratch"),
                Is("confinable on this host (run paths checked against a stand-in)".into()),
            ),
            (
                confinable("scratch", scratch_dir_stack()),
                Some(&AlwaysRejects),
                NotReady,
                "sandbox",
                Some("scratch"),
                has(&["cannot confine"]),
            ),
            // A stack that composes-errors (an unknown key slipped past load).
            (
                confinable("repo-only", malformed),
                Some(&AlwaysConfines),
                Indeterminate,
                "sandbox",
                Some("repo-only"),
                has(&["bogus_key"]),
            ),
            (
                confinable("repo-only", sandboxed_stack()),
                Some(&Panics),
                Indeterminate,
                "sandbox",
                Some("repo-only"),
                has(&["panicked"]),
            ),
        ];
        let pg = ChildProcessGroups::new();
        for (requirement, confiner, outcome, label, target, reason) in cases {
            let report = probe_host(std::slice::from_ref(&requirement), confiner, &pg);
            let finding = &report.findings[0];
            assert_eq!(
                (
                    finding.outcome,
                    finding.label.as_str(),
                    finding.target.as_deref()
                ),
                (outcome, label, target),
                "{requirement:?}"
            );
            match reason {
                Is(text) => assert_eq!(finding.reason, text, "{requirement:?}"),
                Has(fragments) => {
                    for fragment in fragments {
                        assert!(finding.reason.contains(&fragment), "{finding:?}");
                    }
                }
            }
            assert_eq!(report.is_ready(), outcome == Ready, "{requirement:?}");
        }
    }

    /// A `network off` stack whose second level sets `memory "64M"`.
    fn memory_stack() -> SandboxStack {
        let mut stack = sandboxed_stack();
        stack
            .0
            .push(SandboxPolicy::new(SettingsTree::from_entries(vec![
                SettingsEntry {
                    key: "memory".into(),
                    line: 3,
                    value: Some(SettingsValue::Scalar("64M".into())),
                    block: None,
                },
            ])));
        stack
    }

    #[test]
    fn a_ceiling_row_fails_without_cgroups() {
        use crate::cgroup::{fake, Ceiling};
        use ProbeOutcome::{Indeterminate, NotReady, Ready};
        // (the ceilings, the installed backend, the outcome and reason for the memory
        // stack, and the reason for the same stack with no ceiling, judged on its
        // confinement alone). The ceiling is judged before the backend, so no backend at
        // all still names it.
        type Case<'a> = (
            &'a MemoryCeilings,
            Option<&'a dyn Confiner>,
            ProbeOutcome,
            String,
            (ProbeOutcome, &'a str),
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let (tree, _, _) = fake::capped(
            tmp.path(),
            Ceiling {
                memory: 14 << 30,
                swap: 2 << 30,
            },
        )
        .unwrap();
        let host_reason = "its unit afkd.service does not set Delegate=yes, so afkd may not \
                           make cgroups under it";
        let host = MemoryCeilings::Uncapped {
            reason: host_reason.into(),
            cause: UncappedCause::Host,
        };
        let capped = MemoryCeilings::Capped(tree);
        let unmanaged = MemoryCeilings::unmanaged();
        let rejected = "the confinement backend cannot confine this policy here: confinement \
                        failed: cannot honor on this platform";
        let unconfinable = "no confinement backend on this host";
        let confinable = "confinable on this host";
        let cases: [Case<'_>; 6] = [
            (
                &host,
                Some(&AlwaysConfines),
                NotReady,
                format!("sets a memory ceiling, but afkd cannot make cgroups here: {host_reason}"),
                (Ready, confinable),
            ),
            (
                &host,
                None,
                NotReady,
                format!("sets a memory ceiling, but afkd cannot make cgroups here: {host_reason}"),
                (NotReady, unconfinable),
            ),
            (
                &unmanaged,
                Some(&AlwaysConfines),
                Indeterminate,
                "sets a memory ceiling; only a daemon its service unit starts with --managed \
                 makes cgroups, so this pass cannot tell — `afkd @host doctor` asks the running \
                 daemon"
                    .into(),
                (Ready, confinable),
            ),
            (
                &capped,
                Some(&AlwaysConfines),
                Ready,
                "confinable on this host, memory capped at 64M and swap at 2G".into(),
                (Ready, confinable),
            ),
            (
                &capped,
                Some(&AlwaysRejects),
                NotReady,
                rejected.into(),
                (NotReady, rejected),
            ),
            (
                &capped,
                None,
                NotReady,
                unconfinable.into(),
                (NotReady, unconfinable),
            ),
        ];
        for (ceilings, confiner, outcome, reason, (plain, plain_reason)) in cases {
            assert_eq!(
                probe_confinable(&memory_stack(), confiner, ceilings),
                (outcome, reason.clone()),
                "{reason}"
            );
            assert_eq!(
                probe_confinable(&sandboxed_stack(), confiner, ceilings),
                (plain, plain_reason.to_owned()),
                "{reason}"
            );
        }

        // The memory row, always ready, in the daemon log's own words.
        for (ceilings, reason) in [
            (
                &capped,
                "each run capped at 14G of memory and 2G of swap by default".to_owned(),
            ),
            (&host, format!("runs are not capped: {host_reason}")),
        ] {
            assert_eq!(
                memory_finding(ceilings),
                ProbeFinding {
                    label: "memory".into(),
                    target: None,
                    outcome: Ready,
                    reason,
                }
            );
        }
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

    /// Plants a `+x` shell stub `prog` in a fresh temp dir, prepends that dir to
    /// `PATH`, probes `prog --version`, then restores `PATH` — the resolve-then-run
    /// path exercised end to end against a script whose output we control. Returns
    /// the sole finding.
    fn probe_stub(prog: &str, script: &str) -> ProbeFinding {
        use std::os::unix::fs::PermissionsExt;
        let _guard = PATH_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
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
        // version, never the resolved path nor a bare "runnable".
        let finding = probe_stub("afkd-versioned-probe", "#!/bin/sh\necho 'stubtool 9.9.9'\n");
        assert_eq!(finding.outcome, ProbeOutcome::Ready);
        assert_eq!(finding.reason, "stubtool 9.9.9");
        assert!(!finding.reason.contains("resolved at"));
        assert!(!finding.reason.contains("runnable"));
        assert!(!finding.reason.contains('/'));
        // The first non-empty line, trimmed; a blank one falls back to the plain `runs`
        // (a version on stderr only, say), never blank and never a path.
        assert_eq!(
            version_reason("\n  \n  claude 2.1.4  \nignored second line\n"),
            "claude 2.1.4"
        );
        assert_eq!(version_reason(""), "runs");
        assert_eq!(version_reason("   \n\t\n"), "runs");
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
    fn is_executable_file_requires_a_regular_file_with_the_x_bit() {
        // The `PATH` probe's actual predicate. Finding a real program, or missing an
        // absent one, reaches only the absent arm (`metadata` errors), so a probe that
        // accepted *any* existing entry would pass — these are the entries that tell the
        // two apart. Asserted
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
