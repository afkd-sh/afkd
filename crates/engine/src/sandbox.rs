//! The confinement carriage seam (ADR-0011): the opaque [`SandboxStack`] of
//! [`SandboxPolicy`] attachments the engine carries to the spawn chokepoint but never
//! interprets, plus the OS-free data the composition algebra and its backends deal in.
//! The meet and the `Confiner` port live in the key-aware `afkd-sandbox` crate; a policy
//! travels as structural context like `working_dir`, not as worker settings.

use std::collections::BTreeMap;
use std::path::PathBuf;

use afkd_lang::SettingsTree;
use serde::{Deserialize, Serialize};

/// The spawn directories a confining backend deals with though the policy never names
/// them: the working directory the spawn starts in, and the structural dirs afkd makes for
/// the run, which stay bound whatever the policy says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnDirs {
    /// The directory the spawn starts in, bound only as the composed grant reaches it:
    /// read-write, read-only, or not at all. When no grant reaches it, the backend puts an
    /// empty unwritable dir at that path, so the spawn still starts there but sees only the
    /// paths the jail grants under it and a write is refused. `None` inherits the parent's
    /// cwd.
    pub working_dir: Option<PathBuf>,
    /// Extra directories bound read-write whatever the policy says, such as a worktree
    /// body's backing store. Like `read_only_carveouts` and `read_only_paths`, they stay
    /// structural.
    pub granted_dirs: Vec<PathBuf>,
    /// Subpaths of a read-write structural dir forced read-only. They are applied after the
    /// read-write dirs, ancestor before descendant, so a backend where a later bind wins
    /// renders the island read-only. Which subpaths, and why, is the worktree adapter's call.
    pub read_only_carveouts: Vec<PathBuf>,
    /// Paths bound read-only where no grant reaches them, such as a file a confined agent
    /// runs but the policy does not name. One under a read-write dir is a read-only island
    /// in it. One a read-only grant reaches (its closest grant is read-only) is left to that
    /// grant, and one a grant names exactly keeps the grant's mode.
    pub read_only_paths: Vec<PathBuf>,
    /// The run context a deferred `@{run:KEY}` sandbox path late-binds against at spawn,
    /// built from the `RunContext` rather than the child env so a user's
    /// `AFKD_SCRATCH_DIR` cannot move the boundary. Empty means no deferral.
    pub context: BTreeMap<String, String>,
}

impl SpawnDirs {
    /// Builds the spawn dirs from a working directory and the granted dirs, with no
    /// carve-outs.
    #[must_use]
    pub fn new(working_dir: Option<PathBuf>, granted_dirs: Vec<PathBuf>) -> Self {
        Self {
            working_dir,
            granted_dirs,
            read_only_carveouts: Vec::new(),
            read_only_paths: Vec::new(),
            context: BTreeMap::new(),
        }
    }

    /// A copy of these dirs with `read_only_carveouts` set.
    #[must_use]
    pub fn with_carveouts(mut self, read_only_carveouts: Vec<PathBuf>) -> Self {
        self.read_only_carveouts = read_only_carveouts;
        self
    }

    /// A copy of these dirs with `read_only_paths` set.
    #[must_use]
    pub fn with_read_only_paths(mut self, read_only_paths: Vec<PathBuf>) -> Self {
        self.read_only_paths = read_only_paths;
        self
    }

    /// A copy of these dirs carrying `context`, the run-context map deferred paths bind
    /// against.
    #[must_use]
    pub fn with_context(mut self, context: BTreeMap<String, String>) -> Self {
        self.context = context;
        self
    }
}

/// One sandbox attachment: the opaque policy tree of a resolved `sandbox`, carried to the
/// chokepoint and never interpreted here, and the name it was declared under, for a
/// diagnostic to name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    /// The confinement policy body; the engine inspects no key of it.
    policy: SettingsTree,
    /// The declared name of the sandbox it is attached as, `None` until a scope names it.
    name: Option<String>,
}

impl SandboxPolicy {
    /// Builds an attachment from a settings tree, carried uninterpreted, with no name.
    #[must_use]
    pub fn new(policy: SettingsTree) -> Self {
        Self { policy, name: None }
    }

    /// This attachment as the sandbox declared `name`.
    #[must_use]
    pub fn named(mut self, name: &str) -> Self {
        self.name = Some(name.to_owned());
        self
    }

    /// The declared name of the sandbox it is attached as, when a scope named it.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The opaque policy tree, read only by the `afkd-sandbox` algebra.
    #[must_use]
    pub fn policy(&self) -> &SettingsTree {
        &self.policy
    }
}

/// The containment chain of sandbox attachments for one spawn, outermost first. The meet
/// is commutative, so the order serves only diagnostics naming which attachment a value
/// came from. An empty stack means the spawn is unconfined.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxStack(pub Vec<SandboxPolicy>);

/// A generic, OS-free launch plan, the result of confining one spawn: prepend
/// [`launcher`](LaunchPlan::launcher) to the original program and args and add
/// [`env`](LaunchPlan::env) to the child. Every isolation launcher confines by being the
/// program you exec around the real one, so plain strings express it. An empty launcher
/// is the identity.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LaunchPlan {
    /// The launcher program and its leading arguments; empty spawns the original unchanged.
    pub launcher: Vec<String>,
    /// Environment variables to add to or override on the spawned child.
    pub env: Vec<(String, String)>,
}

// Prints `env`'s names without their values, which may carry a credential.
impl std::fmt::Debug for LaunchPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("LaunchPlan")
            .field("launcher", &self.launcher)
            .field("env", &env)
            .finish()
    }
}

impl LaunchPlan {
    /// The identity plan: no launcher, no env additions.
    #[must_use]
    pub fn identity() -> Self {
        Self::default()
    }
}

/// A backend's refusal to produce a [`LaunchPlan`] for a composed policy: the platform
/// cannot honour it. The spawn then fails closed rather than silently under-confining.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinementError(String);

impl ConfinementError {
    /// Builds a confinement error from a backend's diagnostic message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ConfinementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "confinement failed: {}", self.0)
    }
}

impl std::error::Error for ConfinementError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_stack_of_two_policies_round_trips_through_serde_json() {
        let tree = |key: &str, atoms: &[&str]| {
            SettingsTree::from_entries(vec![afkd_lang::SettingsEntry {
                key: key.to_owned(),
                line: 3,
                value: Some(afkd_lang::SettingsValue::List(
                    atoms.iter().map(|atom| (*atom).to_owned()).collect(),
                )),
                block: None,
            }])
        };
        let stack = SandboxStack(vec![
            SandboxPolicy::new(tree("read_only", &["/srv", "/opt/日本"])).named("strict"),
            SandboxPolicy::new(tree("network", &[])),
        ]);
        let text = serde_json::to_string(&stack).unwrap();
        let read: SandboxStack = serde_json::from_str(&text).unwrap();
        assert_eq!(read, stack);
        assert_eq!(read.0[0].name(), Some("strict"));
        assert_eq!(read.0[1].name(), None);
    }

    #[test]
    fn the_spawn_dirs_builders_each_add_one_field_and_disturb_no_other() {
        // The two builder arms the engine carries blindly (ADR-0015 §6, ADR-0011 §4.3):
        // each returns a copy carrying its value and leaves every other field exactly as
        // it was, so chaining them cannot silently drop the earlier one. Realistic
        // operands: a worktree copy plus its `.git` backing store, the read-only
        // carve-outs the worktree adapter forces inside a read-write grant, and a
        // populated `@{run:…}` context map (a packaged, stamped run dir).
        let base = SpawnDirs::new(
            Some(PathBuf::from("/wt/260722-141802-card-IZBI0GeQ-1")),
            vec![
                PathBuf::from(
                    "/home/u/.local/state/afkd/runs/afkd.selfdev/260722-141802-card-IZBI0GeQ-1",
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
                "scratch_dir".to_owned(),
                "/home/u/.local/state/afkd/runs/afkd.selfdev/260722-141802-card-IZBI0GeQ-1"
                    .to_owned(),
            ),
            (
                "name".to_owned(),
                "260722-141802-card-IZBI0GeQ-1".to_owned(),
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
        assert_eq!(only_context.read_only_carveouts, [] as [PathBuf; 0]);

        // The read-only paths ride beside the carve-outs, neither replacing the other.
        let exe = vec![PathBuf::from("/home/u/.local/bin/afkd")];
        let served = both.clone().with_read_only_paths(exe.clone());
        assert_eq!(served.read_only_paths, exe);
        assert_eq!(served.read_only_carveouts, carveouts);
        assert_eq!(both.read_only_paths, [] as [PathBuf; 0]);

        // The source is untouched: these are copies, not in-place mutation.
        assert_eq!(base.read_only_carveouts, [] as [PathBuf; 0]);
        assert!(base.context.is_empty());
    }
}
