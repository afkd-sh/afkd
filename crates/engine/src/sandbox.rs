//! The confinement **carriage** seam (ADR-0011 §6/§7): the opaque
//! [`SandboxStack`] of one or more [`SandboxPolicy`] attachments the engine
//! carries to the spawn chokepoint but **never interprets**, plus the OS-free
//! confinement *data* types ([`SpawnDirs`], [`LaunchPlan`], [`ConfinementError`])
//! the composition algebra and its backends deal in.
//!
//! This is the engine half of the ADR-0011 §6 three-layer split. The engine names
//! a confinement *concept* without naming any isolation backend, tool, **or intent
//! key**: it carries the attachment stack alongside the run's other structural
//! facts (`working_dir`, `granted_dirs`, the run token) down to the single
//! process-spawn chokepoint, where the vendor-blind `afkd-sandbox` algebra
//! composes it and a platform-selected backend applies the result (ADR-0011 §7).
//!
//! ## Key-blind and tool-blind carriage
//!
//! The engine reads **nothing** inside a [`SandboxPolicy`]: it is an opaque
//! [`SettingsTree`] moved as data, exactly like `working_dir`. The per-axis meet
//! that reduces a [`SandboxStack`] to one effective policy — and the
//! `afkd_sandbox::Confiner` port that consumes that composed policy
//! — live in the key-aware `afkd-sandbox` crate (ADR-0011 §6), **not here**. The
//! `Confiner` port was *moved out* of this module by ADR-0011 §6, because it now
//! consumes an *interpreted* `ResolvedPolicy`, so it belongs with that type.
//!
//! ## A policy is structural context, not worker settings
//!
//! A [`SandboxPolicy`] travels like `working_dir`/`granted_dirs`: it is a
//! **structural fact about the spawn**, decided by the config author at wiring
//! time, not a bag of vendor settings flowing through the [`crate::worker::Worker`]
//! seam. The [`crate::worker::WorkerTask`] therefore stays settings-free
//! (ADR-0006 §5 / ADR-0007 §5.1) — it carries an *opaque* stack, not interpreted
//! keys. The engine reads nothing inside the policy; only `afkd-sandbox` does.

use std::collections::BTreeMap;
use std::path::PathBuf;

use afkd_config::SettingsTree;

/// The **structural** spawn directories a confinement backend must bind even
/// though the policy never names them (ADR-0008 §4).
///
/// A deny-by-default sandbox that cannot see its own working directory is broken:
/// the worktree a step runs in is read-write *by construction*, not by being
/// declared in the policy. The engine already tracks these facts
/// ([`crate::worker::WorkerTask::working_dir`]/`granted_dirs`,
/// [`crate::context::RunContext::working_dir`]), so the chokepoint folds them into
/// the composed policy (`afkd_sandbox::compose`) before the backend binds them
/// read-write automatically; the policy declares only what is *not* derivable.
///
/// This is plain structural data — `PathBuf`s, exactly as `working_dir` is
/// already carried — so the port stays OS-free (no `std::process`, no `Command`):
/// the backend turns these paths into bind arguments as pure strings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnDirs {
    /// The spawn's working directory (the worktree/step dir), bound **read-write**
    /// by a confining backend regardless of the policy. `None` ⇒ the spawn
    /// inherits the parent's cwd and there is no structural dir to bind from here
    /// (the policy still governs everything it declares).
    pub working_dir: Option<PathBuf>,
    /// Extra directories the engine granted the spawn beyond `working_dir`
    /// (e.g. the run's scratch dir, or a worktree step's backing store). Bound
    /// **read-write** by a confining backend, structural like `working_dir`. Empty
    /// when none were granted.
    pub granted_dirs: Vec<PathBuf>,
    /// **Read-only carve-outs inside the read-write structural grant.** Subpaths
    /// of a `granted_dir` (or `working_dir`) that must be forced **read-only** even
    /// though their parent is read-write — a read-only island in a read-write
    /// region. The structural-dir forcing applies these **after** the read-write
    /// dirs, so the carve-out survives over its read-write parent (the composed
    /// grant is canonical-sorted, ancestor-before-descendant, so a backend that
    /// lets a later bind win renders the carve-out read-only). Empty when none.
    ///
    /// This is a **generic structural shape** — the engine names no reason a
    /// subpath is carved out (it carries plain `PathBuf`s, like `granted_dirs`).
    /// The worktree adapter (`afkd-system`) is the only layer that decides *which*
    /// subpaths of a backing store to carve out and why (ADR-0015 §6); the engine
    /// and the policy algebra stay blind to that decision.
    pub read_only_carveouts: Vec<PathBuf>,
    /// The **run context** the composer late-binds any deferred `@{run:KEY}` sandbox
    /// path against (ADR-0011 §4.3): a `read_only`/`read_write` path naming a context key
    /// (`@{run:scratch_dir}`, …) resolves against this `key → value` map at spawn, not at
    /// config load. It is built from the fire's `RunContext` (`run_context_map`), **not**
    /// its child env, so a user's `env { AFKD_SCRATCH_DIR "…" }` cannot move the boundary.
    /// Plain carried data like the dirs above — the composer reads it, the engine
    /// interprets nothing. **Empty ⇒ no deferral**: a path carrying no deferred ref is
    /// untouched, so the default/no-policy spawn path is unchanged.
    pub context: BTreeMap<String, String>,
}

impl SpawnDirs {
    /// Build the structural dirs from a working directory and the granted dirs,
    /// with no read-only carve-outs. All carried, never interpreted by the engine —
    /// the backend binds them. Use [`SpawnDirs::with_carveouts`] to add carve-outs.
    pub fn new(working_dir: Option<PathBuf>, granted_dirs: Vec<PathBuf>) -> Self {
        Self {
            working_dir,
            granted_dirs,
            read_only_carveouts: Vec::new(),
            context: BTreeMap::new(),
        }
    }

    /// A copy of these structural dirs with `read_only_carveouts` set: subpaths of
    /// a read-write structural dir to force read-only (ADR-0015 §6). Carried
    /// blindly; the worktree adapter decides which subpaths, the policy algebra
    /// applies them after the read-write forcing.
    pub fn with_carveouts(mut self, read_only_carveouts: Vec<PathBuf>) -> Self {
        self.read_only_carveouts = read_only_carveouts;
        self
    }

    /// A copy of these structural dirs carrying `context` — the run-context map the
    /// composer late-binds a deferred `@{run:KEY}` sandbox path against (ADR-0011 §4.3).
    /// The spawn chokepoint hands the fire's `run_context_map` here so a named scratch
    /// dir resolves to the current fire's path (never a child-env override). Empty (the
    /// default) ⇒ no deferral.
    pub fn with_context(mut self, context: BTreeMap<String, String>) -> Self {
        self.context = context;
        self
    }
}

/// One sandbox **attachment**, opaque carriage of a `sandbox` body (ADR-0011 §7).
///
/// Built by the wiring layer from a service's (or, later, an agent/call-site's)
/// resolved `sandbox` (a named top-level [`afkd_config::Sandbox`]'s policy tree,
/// or an inline anonymous one — ADR-0011 §3), and assembled into a
/// [`SandboxStack`] threaded through the run's structural context to the
/// chokepoint exactly like `working_dir`. The engine never interprets it; the
/// vendor-blind `afkd-sandbox` algebra validates + composes the tree's intent
/// keys (`network`/`read_only`/`read_write`), and a platform-selected backend then
/// applies the composed result (ADR-0011 §6/§7).
///
/// ADR-0011 §5 **removed** `enforcement` from the DSL — fail-closed is now an
/// unconditional backend-contract invariant, not a carried setting — so this type
/// wraps **only** the opaque policy tree.
///
/// Cheap to clone (it owns a small settings tree), so it rides on the per-run
/// value types without ceremony.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// The confinement policy body, a vendor-blind [`SettingsTree`] (ADR-0011
    /// §6). Opaque here: the engine stores it and inspects no key; the
    /// `afkd-sandbox` algebra validates and interprets
    /// `network`/`read_only`/`read_write` when it composes the stack.
    policy: SettingsTree,
}

impl SandboxPolicy {
    /// Build an attachment from a vendor-blind settings tree. It is not
    /// interpreted here — only carried (ADR-0011 §6).
    pub fn new(policy: SettingsTree) -> Self {
        Self { policy }
    }

    /// The opaque confinement policy tree. Exposed for the `afkd-sandbox`
    /// algebra to validate + compose — never read by engine or system.
    pub fn policy(&self) -> &SettingsTree {
        &self.policy
    }
}

/// The **containment chain** of sandbox attachments for one spawn, ordered
/// outermost → innermost (ADR-0011 §7) — e.g. `[service, agent, call-site]`.
///
/// Carried by the engine exactly like [`SpawnDirs`]/`working_dir`: an **opaque
/// stack** the engine assembles by *moving* attachment trees and never reads.
/// Stack *assembly* (seeding the service level, appending agent/call-site
/// levels with the ADR-0011 §3 override slot-fill) is key-blind; *composition*
/// — the per-axis meet that reduces the stack to one effective policy — is the
/// job of the vendor-blind `afkd-sandbox` policy-algebra crate (ADR-0011 §6),
/// which is the only layer that interprets the intent keys.
///
/// ## Order is for diagnostics only
///
/// The meet (ADR-0011 §2/§4) is **commutative and associative**, so the composed
/// result is **independent of chain order**. The outermost → innermost ordering
/// is preserved purely so diagnostics can name *which* attachment a value came
/// from; it never changes what the composition computes. An **empty** stack means
/// *no sandbox anywhere in the chain* ⇒ the spawn is unconfined (the deliberate
/// default, ADR-0008 §8 / ADR-0011 §2).
///
/// This type is additive in ADR-0011 slice A: it is defined and exercised by the
/// `afkd-sandbox` algebra, but nothing in the engine carries it yet
/// ([`crate::worker::WorkerTask`]/[`crate::context::RunContext`] still carry the
/// single [`SandboxPolicy`]). Slice B switches the carrying over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxStack(pub Vec<SandboxPolicy>);

/// A generic, OS-free **launch plan**: the result of confining one spawn
/// (ADR-0008 §6). Pure data — it names no isolation tool and no process type, so
/// it lives in the backend-free engine and an adapter can apply it without the
/// engine ever touching a `std::process::Command`.
///
/// Applying the plan means prepending [`launcher`](LaunchPlan::launcher) to the
/// original program+args (the launcher's own program becomes the spawned
/// program; the original program+args become its trailing arguments) and adding
/// [`env`](LaunchPlan::env) to the child's environment. An **empty** launcher is
/// the identity — "spawn exactly as configured" — which is how the no-policy /
/// no-backend default changes no behavior.
///
/// # Why argv-prefix + env (and not a `Command`)
///
/// Every isolation launcher this targets (a Linux namespace launcher, a macOS
/// sandbox profile runner, a container runtime) confines by *being the program
/// you exec, wrapping the real one as its arguments*. That shape is fully
/// expressible as plain strings, so the engine can decide it as data and keep its
/// ports abstract (like [`crate::worker::Worker`]). Env additions cover launchers
/// that pass configuration through the environment; v1 keeps the map minimal
/// (often empty — the argv prefix is the core mechanism).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchPlan {
    /// The isolation launcher program and its arguments, prepended before the
    /// original program+args. The first element is the program to exec; the rest
    /// are its leading arguments. **Empty ⇒ identity** (no launcher; spawn the
    /// original program unchanged) — the no-behavior-change default.
    pub launcher: Vec<String>,
    /// Environment variables to add to (or override on) the spawned child, as
    /// `(key, value)` pairs. Kept minimal in v1 (typically empty — the argv
    /// prefix is the core mechanism); a launcher that needs env configuration
    /// adds it here so the adapter can fold it into the child's environment.
    pub env: Vec<(String, String)>,
}

impl LaunchPlan {
    /// The identity plan: no launcher, no env additions — "spawn as configured".
    /// The default a no-op confiner returns so a present policy still changes no
    /// behavior until a real backend (v1.3) returns a non-empty launcher.
    pub fn identity() -> Self {
        Self::default()
    }

    /// Whether this plan prepends nothing (no launcher). An identity plan leaves
    /// the spawn untouched; the adapter can skip rebuilding the program when so.
    pub fn is_identity(&self) -> bool {
        self.launcher.is_empty()
    }
}

/// A backend's refusal to produce a [`LaunchPlan`] for a composed policy
/// (ADR-0011 §5/§6): the platform cannot honor the policy (no usable launcher,
/// an unsupported OS facility). This is the **mechanism-feasibility** failure
/// class, distinct from the offline `afkd_sandbox::PolicyError`
/// (intent well-formedness). The `afkd_sandbox::Confiner` port is
/// **fallible** so the platform-selected backend can reject a policy at the
/// chokepoint and the spawn fail **closed**, rather than silently under-confine
/// (the unconditional fail-closed invariant, ADR-0011 §5).
///
/// It carries a human-readable message; richer typed variants are a backend
/// concern for a later slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinementError(String);

impl ConfinementError {
    /// Build a confinement error from a backend's diagnostic message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// The backend's diagnostic message.
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ConfinementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "confinement failed: {}", self.0)
    }
}

impl std::error::Error for ConfinementError {}

// The confinement **port** (`Confiner`) lives in `afkd-sandbox` (ADR-0011 §6):
// it now consumes an interpreted `ResolvedPolicy`, so it belongs with that type,
// not in this key-blind carriage module. The engine exposes only the OS-free data
// the port deals in (`LaunchPlan`, `ConfinementError`) plus the opaque
// `SandboxStack`/`SandboxPolicy` carriage and the structural `SpawnDirs`.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_an_opaque_policy_tree() {
        let policy = SandboxPolicy::new(SettingsTree::default());
        // The engine exposes the tree for the algebra but interprets nothing.
        assert_eq!(policy.policy(), &SettingsTree::default());
    }

    #[test]
    fn sandbox_stack_is_an_opaque_ordered_chain() {
        // The stack carries attachments outermost → innermost; the engine moves
        // them and never reads a key. An empty stack is the unconfined default.
        let empty = SandboxStack::default();
        assert!(empty.0.is_empty());
        let service = SandboxPolicy::new(SettingsTree::default());
        let agent = SandboxPolicy::new(SettingsTree::default());
        let stack = SandboxStack(vec![service.clone(), agent.clone()]);
        assert_eq!(stack.0, vec![service, agent]);
        assert_eq!(stack, stack.clone());
    }

    #[test]
    fn identity_launch_plan_prepends_nothing() {
        let plan = LaunchPlan::identity();
        assert!(plan.is_identity());
        assert!(plan.launcher.is_empty());
        assert!(plan.env.is_empty());
    }

    #[test]
    fn a_non_empty_launcher_is_not_the_identity() {
        let plan = LaunchPlan {
            launcher: vec!["isolate".into(), "--isolate-network".into()],
            env: vec![("AFK".into(), "1".into())],
        };
        assert!(!plan.is_identity());
    }

    #[test]
    fn confinement_error_carries_a_message() {
        // The mechanism-feasibility error a backend returns (ADR-0011 §5/§6); the
        // chokepoint turns it into a closed (failed) spawn.
        let err = ConfinementError::new("unsupported on this platform");
        assert_eq!(err.message(), "unsupported on this platform");
        assert!(err.to_string().contains("confinement failed"));
    }

    #[test]
    fn spawn_dirs_carry_the_structural_paths() {
        // The structural dirs are plain carried data: working dir + granted dirs,
        // never interpreted by the engine (a backend binds them).
        let dirs = SpawnDirs::new(
            Some(PathBuf::from("/work/tree")),
            vec![PathBuf::from("/run/scratch")],
        );
        assert_eq!(dirs.working_dir, Some(PathBuf::from("/work/tree")));
        assert_eq!(dirs.granted_dirs, [PathBuf::from("/run/scratch")]);
        // The default is "no structural dirs" (e.g. an inherited cwd).
        assert_eq!(SpawnDirs::default().working_dir, None);
        assert!(SpawnDirs::default().granted_dirs.is_empty());
    }

    #[test]
    fn the_spawn_dirs_builders_each_add_one_field_and_disturb_no_other() {
        // The two builder arms the engine carries blindly (ADR-0015 §6, ADR-0011 §4.3):
        // each returns a copy carrying its value and leaves every other field exactly as
        // it was, so chaining them cannot silently drop the earlier one. Realistic
        // operands: a worktree copy plus its `.git` backing store, the read-only
        // carve-outs the worktree adapter forces inside a read-write grant, and a
        // populated `@{run:…}` context map (a namespaced, stamped run dir).
        let base = SpawnDirs::new(
            Some(PathBuf::from("/wt/260722-141802-card-IZBI0GeQ-1")),
            vec![
                PathBuf::from(
                    "/home/u/.local/state/afkd/runs/afkd::selfdev/260722-141802-card-IZBI0GeQ-1",
                ),
                PathBuf::from("/home/u/git/afkd/.git"),
            ],
        );
        let carveouts = vec![
            PathBuf::from("/home/u/git/afkd/.git/config"),
            PathBuf::from("/home/u/git/afkd/.git/hooks"),
        ];
        let context = BTreeMap::from([
            (
                "scratch_dir".to_string(),
                "/home/u/.local/state/afkd/runs/afkd::selfdev/260722-141802-card-IZBI0GeQ-1"
                    .to_string(),
            ),
            (
                "name".to_string(),
                "260722-141802-card-IZBI0GeQ-1".to_string(),
            ),
        ]);

        let both = base
            .clone()
            .with_carveouts(carveouts.clone())
            .with_context(context.clone());
        assert_eq!(both.read_only_carveouts, carveouts);
        assert_eq!(both.context, context);
        // The fields neither builder names survive both hops unchanged.
        assert_eq!(both.working_dir, base.working_dir);
        assert_eq!(both.granted_dirs, base.granted_dirs);

        // Applied alone, each leaves the other builder's field at its empty default —
        // so neither one fabricates the other's value.
        let only_carveouts = base.clone().with_carveouts(carveouts.clone());
        assert_eq!(only_carveouts.read_only_carveouts, carveouts);
        assert!(only_carveouts.context.is_empty());
        let only_context = base.clone().with_context(context.clone());
        assert_eq!(only_context.context, context);
        assert!(only_context.read_only_carveouts.is_empty());

        // The source is untouched: these are copies, not in-place mutation.
        assert!(base.read_only_carveouts.is_empty());
        assert!(base.context.is_empty());
    }
}
