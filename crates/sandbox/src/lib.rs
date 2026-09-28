//! afkd **sandbox policy algebra** (ADR-0011): the vendor-blind layer that owns
//! the composition *law* — the canonical [`ResolvedPolicy`], the [`compose`]
//! function (validate the intent keys, take the per-axis meet, force the
//! structural dirs read-write), and the [`Confiner`] port that consumes a
//! resolved policy.
//!
//! This crate is the **only** key-aware code below `system` (ADR-0011 §6). It is:
//!
//! - **key-aware** — it interprets the intent keys `network`, `read_only`,
//!   `read_write` (and rejects anything else, including `enforcement`, which
//!   ADR-0011 §5 removed from the DSL). `config`/`engine` stay key-blind: they carry
//!   an opaque [`afkd_config::SettingsTree`] / [`SandboxStack`] and read nothing.
//! - **tool-blind** — it names **no** isolation backend. Mechanism backends (one
//!   per platform launcher) implement [`Confiner`] and translate an
//!   *already-composed, already-validated* [`ResolvedPolicy`] into their launcher.
//! - **pure** — no I/O, no process, no network. [`compose`] is a total function of
//!   its inputs, so the runtime spawn chokepoint (`afkd-system`) and the offline
//!   `validate` path (ADR-0010) share exactly one definition of the law.
//!
//! ## The invariant (ADR-0011 §2)
//!
//! > Every sandbox attachment is a **ceiling** for everything nested inside it. The
//! > effective policy at a spawn is the **meet** (most-restrictive composition) of
//! > every attachment in its containment chain. Composition can only restrict; it
//! > never widens.
//!
//! The meet is **per-axis** ([`NetworkMode`], the filesystem grant), commutative
//! and associative, so it is well-defined at any depth and **independent of chain
//! order** — the [`SandboxStack`]'s order is for diagnostics only.
//!
//! ## Runtime wiring
//!
//! The runtime spawn chokepoint (`afkd-system`) calls [`compose`] per spawn and
//! hands the [`ResolvedPolicy`] to the platform-selected [`Confiner`]; the offline
//! well-formedness check ([`validate`], dirs-free) is reused by the wiring's
//! hermetic `build_services` and by ADR-0010's `validate` path. The stack carries
//! one attachment per enclosing `in_sandbox` scope (ADR-0015 §2 — the service
//! `sandbox NAME` property is sugar for an outermost one), so a lone scope reduces
//! the meet to a validating no-op while nested scopes compose for real; [`compose`]
//! forces the structural dirs (§4.3) either way.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_config::{SettingsTree, SettingsValue};
use afkd_engine::sandbox::{SandboxStack, SpawnDirs};

// Re-export the OS-free confinement data types the port deals in, so a backend
// depending on `afkd-sandbox` gets them (and the [`Confiner`] port) from one place.
// They live in `engine` (OS-free carriage, ADR-0011 §7).
pub use afkd_engine::sandbox::{ConfinementError, LaunchPlan, SpawnDirs as Dirs};

/// The `network` intent key (ADR-0011 §4.1).
const KEY_NETWORK: &str = "network";
/// The `read_only` intent key (ADR-0011 §4.2): a list of paths to bind read-only.
const KEY_READ_ONLY: &str = "read_only";
/// The `read_write` intent key (ADR-0011 §4.2): a list of paths to bind read-write.
const KEY_READ_WRITE: &str = "read_write";

/// The intent keys an attachment may declare (ADR-0011 §4). Anything else is an
/// unknown-key [`PolicyError`] — including `enforcement`, which ADR-0011 §5
/// **removed** from the DSL, so it is just another unknown key here.
const ALLOWED_KEYS: &[&str] = &[KEY_NETWORK, KEY_READ_ONLY, KEY_READ_WRITE];

/// The intent keys an attachment may declare **more than once**: the two fs grants
/// (ADR-0011 §4.2), which are declaration lists a level accumulates in source order.
/// `network` is a single mode (§4.1), so a second `network` line is a fault — it can
/// only ever have meant an override, and silently keeping the first would leave the
/// tighter of the two unapplied.
const REPEATABLE_KEYS: &[&str] = &[KEY_READ_ONLY, KEY_READ_WRITE];

/// This crate's full sandbox-policy vocabulary — the sorted [`ALLOWED_KEYS`] (the
/// `network`/`read_only`/`read_write` intent keys). The sandbox block is parsed by
/// the config layer's *generic* settings tree, so the authority for these keys lives
/// here, not in `afkd-config`; tooling reads this to prove the grammar highlights every
/// policy key (the VS Code grammar drift guard).
pub fn settings_keys() -> Vec<&'static str> {
    let mut keys = ALLOWED_KEYS.to_vec();
    keys.sort_unstable();
    keys
}

/// The `network` values accepted, in privilege order (ADR-0011 §4.1).
const NETWORK_VALUES: [&str; 3] = ["none", "loopback", "host"];

// ---------------------------------------------------------------------------
// Axis: network (§4.1)
// ---------------------------------------------------------------------------

/// The coarse **network** privilege of a composed policy (ADR-0011 §4.1).
///
/// A **total order** in increasing privilege: `None < Loopback < Host`. The
/// derived [`Ord`] *is* the privilege order, so the per-axis meet is simply
/// [`Ord::min`] — the variant declaration order below is therefore load-bearing
/// and must not be reordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum NetworkMode {
    /// No network at all — the most restrictive mode and the **secure default**
    /// when no level in the chain sets the `network` axis (ADR-0011 §4.1).
    #[default]
    None,
    /// An isolated loopback namespace only (more restrictive than full host
    /// network, less than `None`).
    Loopback,
    /// Full host network — the most privileged mode.
    Host,
}

impl NetworkMode {
    /// Parse a `network` value into a [`NetworkMode`], or a [`PolicyError`] for an
    /// unrecognized one (ADR-0011 §4.1). `line` points the diagnostic at the
    /// offending source line.
    fn parse(value: &str, line: usize) -> Result<Self, PolicyError> {
        match value {
            "none" => Ok(NetworkMode::None),
            "loopback" => Ok(NetworkMode::Loopback),
            "host" => Ok(NetworkMode::Host),
            other => Err(PolicyError::new(
                format!(
                    "unknown `network` mode `{other}` (expected one of {})",
                    NETWORK_VALUES.join(", ")
                ),
                line,
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Axis: filesystem (§4.2)
// ---------------------------------------------------------------------------

/// The **per-path** filesystem privilege of a composed policy (ADR-0011 §4.2).
///
/// A total order in increasing privilege `ReadOnly < ReadWrite`, with **absent**
/// (a path not present in [`ResolvedPolicy::fs`]) standing in for the bottom
/// element "none" / invisible. The derived [`Ord`] is that order, so the per-path
/// meet of two *present* modes is [`Ord::min`]; the meet with an absent mode is
/// "none" (the path drops out entirely). The variant order is load-bearing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FsMode {
    /// Visible but not writable (`read_only`).
    ReadOnly,
    /// Visible and writable (`read_write`).
    ReadWrite,
}

// ---------------------------------------------------------------------------
// The resolved, composed policy (§7)
// ---------------------------------------------------------------------------

/// A composed, validated, **canonical** policy — the output of [`compose`]
/// (ADR-0011 §7).
///
/// Deny-by-default is *implicit*: any path **not** present in [`fs`](Self::fs) is
/// invisible to the spawn (mode "none"). `fs` is the normalized composed grant and
/// **already includes** the structural dirs forced to [`FsMode::ReadWrite`]
/// (ADR-0011 §4.3). [`network`](Self::network) is always concrete — the secure
/// default [`NetworkMode::None`] when no level set the axis.
///
/// ## Canonical form
///
/// `fs` is sorted by path (a [`BTreeMap`] under the hood, collected to a `Vec` for
/// a stable public shape) with **one entry per declared path** — no duplicate
/// paths, deterministic order. The *semantics* are the pointwise meet of the
/// per-level access functions (ADR-0011 §4.2); the entry set is the union of the
/// declared prefixes whose composed mode is not "none" (plus the forced structural
/// dirs). How overlapping subtree bindings normalize is this crate's detail
/// (ADR-0011 §12); the meet of access functions is exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPolicy {
    /// The composed network privilege — always concrete (ADR-0011 §4.1).
    pub network: NetworkMode,
    /// The normalized composed filesystem grant: `(path, mode)` sorted by path,
    /// one entry per visible path. Any path absent here is invisible
    /// (deny-by-default). Includes the structural dirs forced read-write
    /// (ADR-0011 §4.3).
    pub fs: Vec<(PathBuf, FsMode)>,
}

// ---------------------------------------------------------------------------
// Validation error (§6)
// ---------------------------------------------------------------------------

/// An attachment that failed **intent validation** (ADR-0011 §6): an unknown key
/// (including the removed `enforcement`, §5), a bad `network` value, or a
/// non-string path entry.
///
/// This is the **offline / load-time** failure class — policy well-formedness,
/// shared by every backend and by the ADR-0010 offline `validate` path. It is
/// distinct from a backend's *mechanism* failure ([`ConfinementError`], §5/§6),
/// which is raised at launch time when a well-formed policy cannot be honored on
/// this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError {
    /// Human-readable description of what is malformed.
    message: String,
    /// Source line the fault is about (`0` when not attributable to a line).
    line: usize,
}

impl PolicyError {
    /// Build a policy error from a message and the source line it concerns.
    fn new(message: impl Into<String>, line: usize) -> Self {
        Self {
            message: message.into(),
            line,
        }
    }

    /// The diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The source line the fault concerns (`0` when none).
    pub fn line(&self) -> usize {
        self.line
    }
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "invalid sandbox policy: {}", self.message)
        } else {
            write!(
                f,
                "invalid sandbox policy (line {}): {}",
                self.line, self.message
            )
        }
    }
}

impl std::error::Error for PolicyError {}

// ---------------------------------------------------------------------------
// The confinement port (§6)
// ---------------------------------------------------------------------------

/// The OS-free **confinement port** — it lives beside the [`ResolvedPolicy`] it
/// consumes, not in the key-blind `engine` (ADR-0011 §6).
///
/// A mechanism backend (one per platform launcher) implements this to translate
/// an already-composed, already-validated [`ResolvedPolicy`] into a [`LaunchPlan`].
/// It is **fallible**: a backend that cannot honor the policy on this platform
/// returns [`ConfinementError`] and the chokepoint fails the spawn **closed**
/// (ADR-0011 §5) — never a silent under-confinement. There is **no** `enforcement`
/// parameter: fail-closed is the contract invariant, not a setting (ADR-0011 §5).
///
/// `Send + Sync` so one confiner can be shared (`Arc`) across the spawning
/// threads, like every other engine port.
///
/// The per-platform mechanism backend crates implement this; the chokepoint
/// ([`afkd_system::ChildProcessGroups`](https://docs.rs/afkd-system)) holds an
/// `Option<Box<dyn Confiner>>` and applies the plan, failing the spawn **closed**
/// if a composed policy needs confinement but no backend is installed (§5).
pub trait Confiner: Send + Sync {
    /// Produce the [`LaunchPlan`] for a spawn under the composed `policy`, or a
    /// [`ConfinementError`] if this backend cannot honor it on this platform
    /// (a closed spawn). The structural dirs are already part of `policy.fs`
    /// (forced read-write, ADR-0011 §4.3), so the port needs no separate dirs
    /// argument.
    fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError>;
}

// ---------------------------------------------------------------------------
// compose (§7) — validate + per-axis meet + structural-dir forcing
// ---------------------------------------------------------------------------

/// Compose a containment [`SandboxStack`] into one effective [`ResolvedPolicy`]
/// (ADR-0011 §7): validate every attachment's intent keys, take the per-axis meet
/// (§4), then force the structural [`SpawnDirs`] to read-write (§4.3).
///
/// - **Empty stack ⇒ `Ok(None)`** — no sandbox anywhere in the chain ⇒ unsandboxed
///   (the deliberate default, ADR-0011 §2). The structural dirs are *not* forced in
///   this case: with no sandbox there is nothing to deny, so nothing to re-grant.
/// - Otherwise `Ok(Some(rp))` with the composed network + fs.
///
/// Pure — no I/O, no process, no network — so the runtime chokepoint and the
/// offline ADR-0010 `validate` share one definition of the law.
///
/// # Errors
///
/// Returns a [`PolicyError`] (offline, load-time) if any attachment declares an
/// unknown key (including the removed `enforcement`, §5) or a bad `network` value.
pub fn compose(
    stack: &SandboxStack,
    dirs: &SpawnDirs,
) -> Result<Option<ResolvedPolicy>, PolicyError> {
    // Empty stack ⇒ unsandboxed. No meet, no forcing (ADR-0011 §2).
    if stack.0.is_empty() {
        return Ok(None);
    }

    // Validate + lift each attachment to its per-axis contribution. (Validation
    // is the same intent check [`validate`] exposes offline — shared, one law.)
    let levels: Vec<LevelPolicy> = stack
        .0
        .iter()
        .map(|p| LevelPolicy::validate(p.policy()))
        .collect::<Result<_, _>>()?;

    let network = meet_network(&levels);
    let mut fs = meet_fs(&levels);

    // §4.3: BEFORE forcing the structural dirs, late-bind any deferred `@{run:KEY}`
    // path against the run's context map. A `read_write "@{run:scratch_dir}"` reaches
    // here as a literal `PathBuf` key (the config const pass left it `Reserved`); rewrite
    // it to the real path, keeping the meet's mode. Fails closed on a missing key.
    resolve_deferred_context_paths(&mut fs, &dirs.context)?;

    // §4.3: AFTER the fs meet, force the structural dirs to ReadWrite, overriding
    // whatever the meet produced for those paths. Never narrowable, at every level.
    force_structural_dirs(&mut fs, dirs);

    Ok(Some(ResolvedPolicy {
        network,
        fs: fs.into_iter().collect(),
    }))
}

/// Validate every attachment's **intent keys** in `stack` without computing the
/// meet or needing any [`SpawnDirs`] (ADR-0011 §6) — the offline, hermetic
/// well-formedness check.
///
/// This is the load-time check the wiring runs in `build_services` (ADR-0010
/// hermeticity: no spawn, no probe) and that the offline `validate` path reuses,
/// so a malformed policy (an unknown key — including the removed `enforcement`,
/// §5 — a bad `network` value, or a non-string path) fails at **load** with a
/// source line, not at first spawn. [`compose`] performs the same per-level
/// validation internally before taking the meet, so the law is defined once.
///
/// An **empty** stack is trivially well-formed (`Ok(())`): no sandbox anywhere
/// ⇒ nothing to validate (it composes to unsandboxed).
///
/// # Errors
///
/// Returns the first [`PolicyError`] any attachment raises (offline, load-time).
pub fn validate(stack: &SandboxStack) -> Result<(), PolicyError> {
    for attachment in &stack.0 {
        LevelPolicy::validate(attachment.policy())?;
    }
    Ok(())
}

/// Whether any attachment in `stack` **declares** a `@{run:KEY}` reference — the
/// question `doctor`'s confinement dry-run asks to decide whether its row should say
/// the run paths were checked against a stand-in context (ADR-0014 §7).
///
/// Deliberately **key-blind**: it scans every value in each attachment's settings tree
/// with [`afkd_config::has_context_ref`] and names no intent key, so it cannot fall out
/// of step with which keys may carry a deferred path. It also reads the **declaration**,
/// not a composed grant — a reference the meet later eliminates was still named, and the
/// answer stays independent of any [`SpawnDirs`] the caller would have to invent.
///
/// Pure, like everything else here: no I/O, no binding, no resolution.
pub fn names_run_path(stack: &SandboxStack) -> bool {
    stack
        .0
        .iter()
        .any(|attachment| tree_names_run_path(attachment.policy()))
}

/// Whether any value anywhere in `tree` carries a `@{run:KEY}` reference — the recursive
/// half of [`names_run_path`]. A sandbox body has no nested block today; the recursion
/// keeps the query total rather than anticipating a shape.
fn tree_names_run_path(tree: &SettingsTree) -> bool {
    tree.entries().iter().any(|entry| {
        let in_value = match &entry.value {
            Some(SettingsValue::Scalar(s)) => afkd_config::has_context_ref(s),
            Some(SettingsValue::List(values)) => {
                values.iter().any(|v| afkd_config::has_context_ref(v))
            }
            None => false,
        };
        in_value || entry.block.as_ref().is_some_and(tree_names_run_path)
    })
}

/// One attachment, validated and lifted to its per-axis contribution (ADR-0011
/// §4). Each axis records whether the level **set** it: an unset axis is ⊤ ("no
/// opinion") and is ignored by the meet so it *inherits* rather than clobbers.
struct LevelPolicy {
    /// The level's `network` mode, or `None` if it did not set the axis.
    network: Option<NetworkMode>,
    /// The level's resolved fs grant as declared prefix entries (most-specific
    /// wins within the level), or `None` if the level set **no** fs line (the
    /// axis is unset and inherits). An empty-but-`Some` map cannot occur — a
    /// level is "set" on fs iff it declared ≥1 line.
    fs: Option<Vec<(PathBuf, FsMode)>>,
}

impl LevelPolicy {
    /// Validate an attachment's opaque tree and lift it (ADR-0011 §4).
    fn validate(tree: &SettingsTree) -> Result<Self, PolicyError> {
        // Unknown keys (incl. the removed `enforcement`, §5) and a repeated
        // single-valued key are load-time faults.
        tree.reject_unknown(ALLOWED_KEYS, REPEATABLE_KEYS)
            .map_err(|e| PolicyError::new(e.problem, e.line))?;

        // network: present ⇒ parse ∈ {none,loopback,host}; absent ⇒ axis unset.
        let network = match find_scalar(tree, KEY_NETWORK)? {
            Some((value, line)) => Some(NetworkMode::parse(value, line)?),
            None => None,
        };

        // fs: gather the level's read_only/read_write declarations in source
        // order. A level is SET on fs iff it declared ≥1 line; within the level
        // the most-specific declared prefix wins, which `resolve_level_fs` folds.
        let ro = string_list(tree, KEY_READ_ONLY)?;
        let rw = string_list(tree, KEY_READ_WRITE)?;
        let fs = if ro.is_empty() && rw.is_empty() {
            None
        } else {
            Some(resolve_level_fs(&ro, &rw))
        };

        Ok(Self { network, fs })
    }
}

/// Read a key's scalar value + line, or `None` if the key is absent. Errors if the
/// key is present but is not a single string (a non-string / list value, §6).
fn find_scalar<'t>(
    tree: &'t SettingsTree,
    key: &str,
) -> Result<Option<(&'t str, usize)>, PolicyError> {
    match tree.entries().iter().find(|e| e.key == key) {
        None => Ok(None),
        Some(entry) => match tree.opt_scalar(key) {
            Some(value) => Ok(Some((value, entry.line))),
            None => Err(PolicyError::new(
                format!("setting `{key}` expects a single value"),
                entry.line,
            )),
        },
    }
}

/// Read a path-list key (`read_only`/`read_write`) as a list of string paths
/// (ADR-0011 §4.2). A lone scalar reads as a one-element list; an absent key as an
/// empty list; a key written on **several lines** as the concatenation of those
/// lines, in source order (`SettingsTree::list`). A present-but-value-less entry (a
/// bare flag / block-only) is a non-string-path fault (§6) — reported at the key's
/// first occurrence, and only when **no** occurrence of the key carries a usable
/// value, since a value-less line beside a valued one simply contributes nothing.
fn string_list(tree: &SettingsTree, key: &str) -> Result<Vec<String>, PolicyError> {
    match tree.entries().iter().find(|e| e.key == key) {
        None => Ok(Vec::new()),
        Some(entry) => {
            let list = tree.list(key);
            if list.is_empty() {
                // The key is present but carries no usable string value.
                Err(PolicyError::new(
                    format!("setting `{key}` expects one or more path values"),
                    entry.line,
                ))
            } else {
                Ok(list)
            }
        }
    }
}

/// Resolve **one level's** fs grant: apply the read_only/read_write declarations in
/// source order so the **most-specific declared prefix wins** (ADR-0011 §4.2:
/// `read_write "/a"` then `read_only "/a/b"` ⇒ `/a/b` is ro). The level's grant is
/// the resulting per-declared-path map; paths it never declares are "none" under
/// this level's access function.
///
/// Implementation: insert each declaration into a map keyed by path. A later
/// declaration of the **same** path overrides an earlier one (last wins for an
/// exact path). Distinct paths (incl. nested ones like `/a` and `/a/b`) are both
/// kept as declared prefixes — the *access function* (`level_access`) does the
/// most-specific-prefix lookup, so nesting is handled at evaluation time.
fn resolve_level_fs(read_only: &[String], read_write: &[String]) -> Vec<(PathBuf, FsMode)> {
    let mut map: BTreeMap<PathBuf, FsMode> = BTreeMap::new();
    // Source order across both lists is what "most specific wins" relies on; we
    // preserve the documented intent by letting read_write and read_only entries
    // for the *same exact path* resolve last-wins. Different paths coexist.
    for p in read_only {
        map.insert(PathBuf::from(p), FsMode::ReadOnly);
    }
    for p in read_write {
        map.insert(PathBuf::from(p), FsMode::ReadWrite);
    }
    map.into_iter().collect()
}

/// The network meet (ADR-0011 §4.1): **min** over the levels that SET the axis; the
/// secure default [`NetworkMode::None`] when no level set it. [`NetworkMode`]'s
/// [`Ord`] is the privilege order, so `min` is the meet directly.
fn meet_network(levels: &[LevelPolicy]) -> NetworkMode {
    levels
        .iter()
        .filter_map(|l| l.network)
        .min()
        .unwrap_or(NetworkMode::None)
}

/// The filesystem meet (ADR-0011 §4.2, Model A): the **pointwise meet** of the
/// per-level access functions over the levels that SET the fs axis.
///
/// Algorithm:
/// 1. Collect the **set** levels (those with ≥1 fs line). A level unset on fs is
///    ⊤ and inherits — it is ignored here (it does not clamp anything).
/// 2. If **no** level set fs ⇒ the secure default: an empty grant (only the
///    structural dirs, forced later, are visible — ADR-0011 §4.2 / §4.3).
/// 3. Otherwise the candidate paths are the **union of every declared prefix**
///    across the set levels. At each candidate path P the composed mode is the
///    `min` over the set levels of that level's access at P (`level_access`),
///    where "absent under a level" = "none" = the path drops out (an `Option`
///    `None` poisons the meet to none). Keep P iff the composed mode is not none.
///
/// This is faithful to the §4.2 table: `min(rw, rw)=rw`, `min(ro, rw)=ro`,
/// disjoint grants → each path is none under the other level → both gone.
fn meet_fs(levels: &[LevelPolicy]) -> BTreeMap<PathBuf, FsMode> {
    let set: Vec<&[(PathBuf, FsMode)]> = levels.iter().filter_map(|l| l.fs.as_deref()).collect();

    // Secure default: no level set fs ⇒ empty (structural dirs added afterwards).
    if set.is_empty() {
        return BTreeMap::new();
    }

    // Candidate paths: the union of every declared prefix across the set levels.
    let mut candidates: BTreeMap<PathBuf, ()> = BTreeMap::new();
    for grant in &set {
        for (path, _) in *grant {
            candidates.insert(path.clone(), ());
        }
    }

    // Pointwise meet at each candidate path across ALL set levels.
    let mut composed: BTreeMap<PathBuf, FsMode> = BTreeMap::new();
    for path in candidates.keys() {
        let mut mode: Option<FsMode> = Some(FsMode::ReadWrite); // ⊤ for the fold
        for grant in &set {
            // `None` here = this level grants "none" at `path` ⇒ meet collapses
            // to none; the path drops out entirely (the §4.2 disjoint footgun).
            mode = match (mode, level_access(grant, path)) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => None,
            };
            if mode.is_none() {
                break;
            }
        }
        if let Some(m) = mode {
            composed.insert(path.clone(), m);
        }
    }
    composed
}

/// One level's **access function** evaluated at `path` (ADR-0011 §4.2): the mode of
/// the **most-specific declared prefix** of `path` in this level's grant, or `None`
/// ("none" / invisible) if no declared prefix covers it.
///
/// "Most specific" = the longest declared prefix that is an ancestor-or-equal of
/// `path`. This is what makes `read_write "/a"; read_only "/a/b"` give `/a/b` ro
/// while `/a` stays rw under *this* level.
fn level_access(grant: &[(PathBuf, FsMode)], path: &Path) -> Option<FsMode> {
    grant
        .iter()
        .filter(|(prefix, _)| is_prefix_of(prefix, path))
        // Longest matching prefix wins (most specific); tie-break is impossible
        // since paths in a level's grant are distinct.
        .max_by_key(|(prefix, _)| prefix.components().count())
        .map(|(_, mode)| *mode)
}

/// Whether `prefix` is an ancestor-or-equal of `path` (component-wise), so a
/// declared prefix covers `path` (ADR-0011 §4.2 prefix semantics).
fn is_prefix_of(prefix: &Path, path: &Path) -> bool {
    path.starts_with(prefix)
}

/// Late-bind any deferred `@{run:KEY}` path in the composed `fs` map against the run's
/// context map (ADR-0011 §4.3): a `read_only`/`read_write` path naming a context key
/// (`@{run:scratch_dir}`, …) survives the config const pass as a literal (`Reserved`), so
/// the meet keys it on that literal `PathBuf`; here we rewrite that key to the resolved
/// path, preserving its [`FsMode`]. A path carrying **no** ref is untouched, so the common
/// (and empty-`context`) case is byte-for-byte unchanged. Ancestor-before-descendant
/// order is re-established by the `BTreeMap` on re-insert.
///
/// The interpolation itself is [`afkd_config::bind_run_context`] — the **one**
/// implementation, shared with the interpreter's step operands and the runner's
/// `work_dir`/`env` binding, so the composer and those surfaces cannot drift on what a
/// deferred reference resolves to. The map is built from the run's `RunContext`, not its
/// child env, so an `env { AFKD_SCRATCH_DIR "…" }` binding cannot move the boundary.
///
/// # Errors
///
/// A [`PolicyError`] (line `0` — the spawn-time context, not a source line) if a
/// referenced key is absent from `context`: a named-but-unresolvable scratch dir **fails
/// closed** rather than binding a literal `@{run:…}` path.
fn resolve_deferred_context_paths(
    fs: &mut BTreeMap<PathBuf, FsMode>,
    context: &BTreeMap<String, String>,
) -> Result<(), PolicyError> {
    // Collect the deferred keys first so we can mutate the map without iterating it.
    let deferred: Vec<PathBuf> = fs
        .keys()
        .filter(|p| afkd_config::has_context_ref(&p.to_string_lossy()))
        .cloned()
        .collect();
    for key in deferred {
        let literal = key.to_string_lossy();
        let resolved = afkd_config::bind_run_context(&literal, context)
            .map_err(|msg| PolicyError::new(format!("sandbox path: {msg}"), 0))?;
        if let Some(mode) = fs.remove(&key) {
            fs.insert(PathBuf::from(resolved), mode);
        }
    }
    Ok(())
}

/// Force the structural dirs to [`FsMode::ReadWrite`] in the composed grant
/// (ADR-0011 §4.3), then force the read-only carve-outs to [`FsMode::ReadOnly`]
/// inside them (ADR-0015 §6).
///
/// The spawn's `working_dir` (if any) and each `granted_dir` are **always**
/// read-write at every level, never narrowable by the meet. This runs **after** the
/// meet and **overrides** whatever it produced for those paths — even if the meet
/// made them "none" (absent).
///
/// The `read_only_carveouts` are subpaths of a structural read-write dir that must
/// be **read-only** (e.g. a worktree backing store's escape-vector carve-outs,
/// ADR-0015 §6: a confined agent must not write the dirs whose contents afkd runs
/// **unconfined**). They are forced **after** the read-write dirs, so a carve-out
/// inside a read-write parent ends up read-only. The composed grant is canonically
/// sorted ancestor-before-descendant (a [`BTreeMap`] of paths), so a backend that
/// renders binds in that order with later-bind-wins semantics produces the carve-out
/// as a read-only island inside its read-write parent — the security property
/// (proven by the live escape test). The carry is **generic**: this layer names no
/// VCS path; the worktree adapter chose the carve-outs (ADR-0015 §6).
fn force_structural_dirs(fs: &mut BTreeMap<PathBuf, FsMode>, dirs: &SpawnDirs) {
    if let Some(working_dir) = &dirs.working_dir {
        fs.insert(working_dir.clone(), FsMode::ReadWrite);
    }
    for granted in &dirs.granted_dirs {
        fs.insert(granted.clone(), FsMode::ReadWrite);
    }
    // AFTER the read-write structural dirs: carve sub-islands back to read-only.
    // Order matters — a carve-out inserted after its read-write parent wins for its
    // exact path, and the canonical sort emits it after the parent so the backend's
    // later bind renders it read-only over the read-write region (ADR-0015 §6).
    for carveout in &dirs.read_only_carveouts {
        fs.insert(carveout.clone(), FsMode::ReadOnly);
    }
}

#[cfg(test)]
mod tests {
    //! Exhaustive composition tests on **synthetic multi-level stacks** (ADR-0011
    //! §10): build 2–3 attachment levels and assert the composed [`ResolvedPolicy`].
    //! The levels model the nesting depth `in_sandbox` scopes reach at runtime
    //! (ADR-0015 §2). Trees are assembled directly — this crate parses no tokens.

    use super::*;
    use afkd_config::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_engine::sandbox::SandboxPolicy;

    /// Build a sandbox attachment from `(key, value)` entries at the given lines.
    fn attach(entries: Vec<(&str, SettingsValue, usize)>) -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(
            entries
                .into_iter()
                .map(|(key, value, line)| SettingsEntry {
                    key: key.to_string(),
                    line,
                    value: Some(value),
                    block: None,
                })
                .collect(),
        ))
    }

    fn scalar(v: &str) -> SettingsValue {
        SettingsValue::Scalar(v.into())
    }

    fn list(items: &[&str]) -> SettingsValue {
        SettingsValue::List(items.iter().map(|s| s.to_string()).collect())
    }

    /// Compose a stack of attachments with no structural dirs, expecting success.
    fn compose_ok(levels: Vec<SandboxPolicy>) -> ResolvedPolicy {
        compose(&SandboxStack(levels), &SpawnDirs::default())
            .expect("valid policy")
            .expect("non-empty stack ⇒ Some")
    }

    /// Compose a stack with the given structural dirs, expecting success.
    fn compose_with_dirs(levels: Vec<SandboxPolicy>, dirs: SpawnDirs) -> ResolvedPolicy {
        compose(&SandboxStack(levels), &dirs)
            .expect("valid policy")
            .expect("non-empty stack ⇒ Some")
    }

    fn fs_entry(path: &str, mode: FsMode) -> (PathBuf, FsMode) {
        (PathBuf::from(path), mode)
    }

    // --- structure / edges -------------------------------------------------

    #[test]
    fn empty_stack_is_unsandboxed_none() {
        let composed = compose(&SandboxStack::default(), &SpawnDirs::default()).expect("ok");
        assert_eq!(composed, None);
        // Even with structural dirs present, an empty stack is unconfined: there is
        // no sandbox to re-grant the dirs into.
        let composed = compose(
            &SandboxStack::default(),
            &SpawnDirs::new(Some(PathBuf::from("/work")), Vec::new()),
        )
        .expect("ok");
        assert_eq!(composed, None);
    }

    #[test]
    fn single_level_stack_validates_and_is_a_no_op_reduction() {
        // One attachment (a lone enclosing scope) ⇒ the meet is a no-op reduction,
        // but compose still validates and forces structural dirs.
        let rp = compose_with_dirs(
            vec![attach(vec![
                ("network", scalar("host"), 1),
                ("read_write", scalar("/repo"), 2),
            ])],
            SpawnDirs::new(Some(PathBuf::from("/work")), Vec::new()),
        );
        assert_eq!(rp.network, NetworkMode::Host);
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/repo", FsMode::ReadWrite),
                fs_entry("/work", FsMode::ReadWrite),
            ]
        );
    }

    // --- deferred `@{run:…}` late-bind (ADR-0011 §4.3) ---------------------

    /// A `SpawnDirs` carrying only the run **context** (no structural dirs), so a
    /// late-bind test isolates the deferral from the structural-dir forcing. Keyed by
    /// context key (`scratch_dir`/`name`), built off the run's `RunContext`.
    fn context_only(pairs: &[(&str, &str)]) -> SpawnDirs {
        SpawnDirs::default().with_context(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn deferred_scratch_ref_resolves_to_the_current_run_at_spawn() {
        // A `read_write "@{run:scratch_dir}"` reaches compose as a literal path;
        // the composer late-binds it against the run context, so it lands as the run's
        // real scratch dir bound read-write — and re-running with a different run id
        // resolves to the NEW dir (proves it is per-run, not frozen at load).
        let level = || attach(vec![("read_write", scalar("@{run:scratch_dir}"), 2)]);

        let a = compose_with_dirs(
            vec![level()],
            context_only(&[(
                "scratch_dir",
                "/home/u/.local/state/afkd/runs/build/260721-024129-A",
            )]),
        );
        assert_eq!(
            a.fs,
            vec![fs_entry(
                "/home/u/.local/state/afkd/runs/build/260721-024129-A",
                FsMode::ReadWrite
            )],
            "the literal ref is gone; the resolved scratch dir is bound rw"
        );

        let b = compose_with_dirs(
            vec![level()],
            context_only(&[(
                "scratch_dir",
                "/home/u/.local/state/afkd/runs/build/260721-030000-B",
            )]),
        );
        assert_eq!(
            b.fs,
            vec![fs_entry(
                "/home/u/.local/state/afkd/runs/build/260721-030000-B",
                FsMode::ReadWrite
            )],
            "a second run resolves to its own run id, not the first"
        );
    }

    #[test]
    fn deferred_ref_inside_a_composite_path_interpolates() {
        // The shipped form is the bare token, but a composite `@{run:scratch_dir}/sub`
        // path (and a `@{run:name}` leaf) must interpolate too — the ref is a substring,
        // not the whole atom.
        let rp = compose_with_dirs(
            vec![attach(vec![
                ("read_only", scalar("@{run:scratch_dir}/cache"), 2),
                ("read_write", scalar("@{run:scratch_dir}/@{run:name}"), 3),
            ])],
            context_only(&[("scratch_dir", "/runs/svc/RUN_ID"), ("name", "RUN_ID")]),
        );
        assert!(
            rp.fs
                .contains(&fs_entry("/runs/svc/RUN_ID/cache", FsMode::ReadOnly)),
            "{:?}",
            rp.fs
        );
        assert!(
            rp.fs
                .contains(&fs_entry("/runs/svc/RUN_ID/RUN_ID", FsMode::ReadWrite)),
            "{:?}",
            rp.fs
        );
    }

    #[test]
    fn a_named_scratch_missing_from_the_context_fails_closed() {
        // AC (fail-closed): if a sandbox names scratch but the run context lacks the key,
        // the spawn must fail rather than bind a literal `@{run:…}` path.
        let err = compose(
            &SandboxStack(vec![attach(vec![(
                "read_write",
                scalar("@{run:scratch_dir}"),
                2,
            )])]),
            &context_only(&[]),
        )
        .expect_err("a missing context key fails closed");
        assert!(
            err.message().contains("scratch_dir"),
            "the error names the unresolved key: {}",
            err.message()
        );
    }

    #[test]
    fn a_path_with_no_deferred_ref_is_untouched() {
        // The common case: a plain absolute path carries no ref, so a non-empty run
        // context changes nothing — the resolve pass is a no-op over it.
        let rp = compose_with_dirs(
            vec![attach(vec![("read_write", scalar("/repo"), 2)])],
            context_only(&[("scratch_dir", "/runs/svc/RUN_ID")]),
        );
        assert_eq!(rp.fs, vec![fs_entry("/repo", FsMode::ReadWrite)]);
    }

    #[test]
    fn a_level_folds_read_write_declared_on_several_lines() {
        // A level's fs declarations are gathered **in source order** across every
        // line of the key (ADR-0011 §4.2), so the two-line shape the shipped
        // examples use — a literal tree plus the per-run scratch dir — grants both.
        // Order between the lines is immaterial to the resulting map, but the
        // presence of the second line is not: dropping it (config C) composes a
        // strictly smaller grant.
        let ctx =
            || context_only(&[("scratch_dir", "/home/u/.local/state/afkd/runs/build/RUN_ID")]);
        let literal = "/srv/déploiement/acme repo";
        let scratch_bound = fs_entry(
            "/home/u/.local/state/afkd/runs/build/RUN_ID",
            FsMode::ReadWrite,
        );

        // A — the literal first, the scratch dir on the following line.
        let a = compose_with_dirs(
            vec![attach(vec![
                ("network", scalar("none"), 1),
                ("read_write", scalar(literal), 2),
                ("read_write", scalar("@{run:scratch_dir}"), 3),
            ])],
            ctx(),
        );
        // B — the same two lines, written the other way round.
        let b = compose_with_dirs(
            vec![attach(vec![
                ("network", scalar("none"), 1),
                ("read_write", scalar("@{run:scratch_dir}"), 2),
                ("read_write", scalar(literal), 3),
            ])],
            ctx(),
        );
        // C — the literal alone, the scratch line never written.
        let c = compose_with_dirs(
            vec![attach(vec![
                ("network", scalar("none"), 1),
                ("read_write", scalar(literal), 2),
            ])],
            ctx(),
        );

        assert_eq!(a.fs, b.fs, "both lines are read whichever comes first");
        assert!(
            a.fs.contains(&fs_entry(literal, FsMode::ReadWrite)),
            "{:?}",
            a.fs
        );
        assert!(a.fs.contains(&scratch_bound), "{:?}", a.fs);
        // A and C are distinguishable: C grants strictly less.
        assert_ne!(a.fs, c.fs);
        assert!(!c.fs.contains(&scratch_bound), "{:?}", c.fs);
        assert!(c.fs.contains(&fs_entry(literal, FsMode::ReadWrite)));

        // The same fold for `read_only`, and for a mixed pair of both keys — both
        // lists reach `resolve_level_fs` whole, as its doc comment specifies.
        let mixed = compose_with_dirs(
            vec![attach(vec![
                ("read_only", scalar("/usr"), 1),
                ("read_write", list(&[literal, "/var/tmp/acme"]), 2),
                ("read_only", list(&["/etc/ssl", "/nix/store"]), 3),
                ("read_write", scalar("@{run:scratch_dir}"), 4),
            ])],
            ctx(),
        );
        for expected in [
            fs_entry("/usr", FsMode::ReadOnly),
            fs_entry("/etc/ssl", FsMode::ReadOnly),
            fs_entry("/nix/store", FsMode::ReadOnly),
            fs_entry(literal, FsMode::ReadWrite),
            fs_entry("/var/tmp/acme", FsMode::ReadWrite),
            scratch_bound.clone(),
        ] {
            assert!(
                mixed.fs.contains(&expected),
                "{expected:?} in {:?}",
                mixed.fs
            );
        }
    }

    #[test]
    fn a_path_key_faults_only_when_no_occurrence_carries_a_value() {
        // `string_list`'s "expects one or more path values" arm reads the *folded*
        // list: a value-less line beside a valued one contributes nothing and is
        // absorbed, while a key whose every occurrence is value-less still faults,
        // reported at its first occurrence.
        let value_less = |line: usize| SettingsEntry {
            key: "read_write".into(),
            line,
            value: None,
            block: None,
        };
        let rescued = compose_ok(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            value_less(2),
            SettingsEntry {
                key: "read_write".into(),
                line: 3,
                value: Some(scalar("/srv/déploiement")),
                block: None,
            },
        ]))]);
        assert!(rescued
            .fs
            .contains(&fs_entry("/srv/déploiement", FsMode::ReadWrite)));

        let err = compose(
            &SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
                value_less(2),
                value_less(3),
            ]))]),
            &SpawnDirs::default(),
        )
        .expect_err("no occurrence carries a usable value");
        assert!(
            err.message().contains("one or more path values"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 2, "reported at the key's first occurrence");
    }

    // --- the declaration-side "did this name a run path" query ---------------

    #[test]
    fn names_run_path_sees_a_deferred_path_in_any_position() {
        // The disclosure `doctor` prints must not depend on WHERE the reference was
        // written, so every shape a real policy uses answers true: the sole `read_write`
        // line, the one-line list form beside a literal, a composite subpath, a
        // `@{run:name}` leaf, and a reference that only appears on a deeper level of the
        // stack.
        let sole = attach(vec![
            ("network", scalar("none"), 1),
            ("read_write", scalar("@{run:scratch_dir}"), 2),
        ]);
        assert!(names_run_path(&SandboxStack(vec![sole])));

        let one_line = attach(vec![(
            "read_write",
            list(&["@{run:scratch_dir}", "/srv/data"]),
            2,
        )]);
        assert!(names_run_path(&SandboxStack(vec![one_line])));

        let composite = attach(vec![("read_only", scalar("@{run:scratch_dir}/logs"), 2)]);
        assert!(names_run_path(&SandboxStack(vec![composite])));

        let named = attach(vec![("read_write", scalar("/var/tmp/@{run:name}"), 2)]);
        assert!(names_run_path(&SandboxStack(vec![named])));

        // Only the innermost level names one — the query is over the whole chain.
        let outer = attach(vec![("network", scalar("none"), 1)]);
        let inner = attach(vec![("read_write", scalar("@{run:scratch_dir}"), 2)]);
        assert!(names_run_path(&SandboxStack(vec![outer, inner])));
    }

    #[test]
    fn names_run_path_is_false_for_a_literal_only_policy() {
        // A policy of literals — however many paths, however deep the strings — named no
        // run path, so its `doctor` row keeps the plain wording.
        let literal = attach(vec![
            ("network", scalar("none"), 1),
            ("read_write", scalar("/srv/repo"), 2),
            (
                "read_only",
                list(&["/usr", "/etc", "/tmp/@run-not-a-ref"]),
                3,
            ),
        ]);
        assert!(!names_run_path(&SandboxStack(vec![literal])));
        // An empty stack names nothing either (no sandbox anywhere in the chain).
        assert!(!names_run_path(&SandboxStack(vec![])));
    }

    #[test]
    fn names_run_path_reads_the_declaration_not_the_composed_grant() {
        // Declaration-based (and key-blind): a reference an inner level's meet
        // eliminates — here the outer level grants nothing, so the composed fs is empty —
        // was still checked against the stand-in, so the row must still disclose it.
        let stack = SandboxStack(vec![
            attach(vec![("read_only", scalar("/srv/repo"), 1)]),
            attach(vec![("read_write", scalar("@{run:scratch_dir}"), 2)]),
        ]);
        let rp = compose(
            &stack,
            &context_only(&[("scratch_dir", "/runs/svc/RUN_ID")]),
        )
        .expect("valid policy")
        .expect("non-empty stack ⇒ Some");
        assert!(
            !rp.fs
                .iter()
                .any(|(path, _)| path.starts_with("/runs/svc/RUN_ID")),
            "the meet dropped the deferred grant: {:?}",
            rp.fs
        );
        assert!(names_run_path(&stack));
    }

    // --- network meet (§4.1 table) -----------------------------------------

    #[test]
    fn network_host_then_none_composes_to_none() {
        // | host | none | none |  child clamps down to none.
        let rp = compose_ok(vec![
            attach(vec![("network", scalar("host"), 1)]),
            attach(vec![("network", scalar("none"), 1)]),
        ]);
        assert_eq!(rp.network, NetworkMode::None);
    }

    #[test]
    fn network_child_cannot_escalate_past_parent() {
        // | loopback | host | loopback |  child cannot escalate above the ceiling.
        let rp = compose_ok(vec![
            attach(vec![("network", scalar("loopback"), 1)]),
            attach(vec![("network", scalar("host"), 1)]),
        ]);
        assert_eq!(rp.network, NetworkMode::Loopback);
    }

    #[test]
    fn network_unset_child_inherits_parent() {
        // | host | (unset) | host |  a level silent on network inherits.
        let rp = compose_ok(vec![
            attach(vec![("network", scalar("host"), 1)]),
            // A level that sets only fs leaves network unset.
            attach(vec![("read_write", scalar("/x"), 1)]),
        ]);
        assert_eq!(rp.network, NetworkMode::Host);
    }

    #[test]
    fn network_unset_everywhere_is_secure_default_none() {
        // | (unset) | (unset) | none |  secure default when no level sets the axis.
        let rp = compose_ok(vec![
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("read_write", scalar("/a"), 1)]),
        ]);
        assert_eq!(rp.network, NetworkMode::None);
    }

    // --- fs meet, Model A (§4.2 table) -------------------------------------

    #[test]
    fn fs_narrow_to_subtree_drops_the_parent() {
        // parent rw "/a", child rw "/a/b" ⇒ only /a/b rw (/a: min(rw,none)=none).
        let rp = compose_ok(vec![
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("read_write", scalar("/a/b"), 1)]),
        ]);
        assert_eq!(rp.fs, vec![fs_entry("/a/b", FsMode::ReadWrite)]);
    }

    #[test]
    fn fs_child_cannot_upgrade_ro_to_rw() {
        // parent ro "/a", child rw "/a" ⇒ /a: min(ro,rw)=ro.
        let rp = compose_ok(vec![
            attach(vec![("read_only", scalar("/a"), 1)]),
            attach(vec![("read_write", scalar("/a"), 1)]),
        ]);
        assert_eq!(rp.fs, vec![fs_entry("/a", FsMode::ReadOnly)]);
    }

    #[test]
    fn fs_silence_inherits_without_clobber() {
        // parent rw "/a", child sets only network ⇒ child inherits parent's fs.
        let rp = compose_ok(vec![
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("network", scalar("none"), 1)]),
        ]);
        assert_eq!(rp.fs, vec![fs_entry("/a", FsMode::ReadWrite)]);
    }

    #[test]
    fn fs_disjoint_grants_become_empty() {
        // parent rw "/a", child rw "/b" (disjoint, both SET) ⇒ both gone.
        let rp = compose_ok(vec![
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("read_write", scalar("/b"), 1)]),
        ]);
        assert!(
            rp.fs.is_empty(),
            "disjoint grants meet to empty: {:?}",
            rp.fs
        );
    }

    #[test]
    fn fs_within_policy_most_specific_prefix_wins() {
        // Within ONE policy: read_write "/a" then read_only "/a/b" ⇒ /a/b is ro,
        // /a stays rw. Single-level stack, so the level's own access function shows.
        let rp = compose_ok(vec![attach(vec![
            ("read_write", scalar("/a"), 1),
            ("read_only", scalar("/a/b"), 2),
        ])]);
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/a", FsMode::ReadWrite),
                fs_entry("/a/b", FsMode::ReadOnly),
            ]
        );
    }

    #[test]
    fn fs_cross_level_most_specific_prefix_clamps_subtree() {
        // parent rw "/a"; child ro "/a/b". The child is SET on fs, so its access
        // function is: /a/b ro, /a none. Meet at /a/b: min(rw, ro)=ro; at /a:
        // min(rw, none)=none. ⇒ only /a/b ro.
        let rp = compose_ok(vec![
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("read_only", scalar("/a/b"), 1)]),
        ]);
        assert_eq!(rp.fs, vec![fs_entry("/a/b", FsMode::ReadOnly)]);
    }

    #[test]
    fn fs_three_levels_compose_pointwise() {
        // Three levels: rw "/a" ; rw "/a" ; ro "/a/b". /a: min(rw,rw,none)=none;
        // /a/b: min(rw,rw,ro)=ro. ⇒ only /a/b ro.
        let rp = compose_ok(vec![
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("read_write", scalar("/a"), 1)]),
            attach(vec![("read_only", scalar("/a/b"), 1)]),
        ]);
        assert_eq!(rp.fs, vec![fs_entry("/a/b", FsMode::ReadOnly)]);
    }

    #[test]
    fn fs_unset_everywhere_secure_default_only_structural_dirs() {
        // No level sets fs (both set only network) ⇒ secure default: only the
        // structural dirs are visible.
        let rp = compose_with_dirs(
            vec![
                attach(vec![("network", scalar("host"), 1)]),
                attach(vec![("network", scalar("host"), 1)]),
            ],
            SpawnDirs::new(Some(PathBuf::from("/work")), Vec::new()),
        );
        assert_eq!(rp.fs, vec![fs_entry("/work", FsMode::ReadWrite)]);
    }

    #[test]
    fn fs_path_list_supports_multiple_paths() {
        // A read_only/read_write list with several paths, single level.
        let rp = compose_ok(vec![attach(vec![
            ("read_write", list(&["/a", "/b"]), 1),
            ("read_only", scalar("/c"), 2),
        ])]);
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/a", FsMode::ReadWrite),
                fs_entry("/b", FsMode::ReadWrite),
                fs_entry("/c", FsMode::ReadOnly),
            ]
        );
    }

    // --- §4.3 structural-dir forcing ---------------------------------------

    #[test]
    fn structural_dirs_forced_rw_even_when_not_in_policy() {
        // working_dir + granted_dirs are RW although no policy names them.
        let rp = compose_with_dirs(
            vec![attach(vec![("network", scalar("none"), 1)])],
            SpawnDirs::new(
                Some(PathBuf::from("/work")),
                vec![PathBuf::from("/run/scratch")],
            ),
        );
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/run/scratch", FsMode::ReadWrite),
                fs_entry("/work", FsMode::ReadWrite),
            ]
        );
    }

    #[test]
    fn structural_dirs_override_a_meet_that_made_them_none() {
        // The meet would drop /work (disjoint grants → empty), but §4.3 forces it
        // back to RW: structural dirs are never narrowable.
        let rp = compose_with_dirs(
            vec![
                attach(vec![("read_write", scalar("/a"), 1)]),
                attach(vec![("read_write", scalar("/b"), 1)]),
            ],
            SpawnDirs::new(Some(PathBuf::from("/work")), Vec::new()),
        );
        assert_eq!(rp.fs, vec![fs_entry("/work", FsMode::ReadWrite)]);
    }

    #[test]
    fn structural_dir_overrides_a_meet_that_made_it_read_only() {
        // The meet makes /work ro (parent ro, child ro), but §4.3 forces it RW.
        let rp = compose_with_dirs(
            vec![
                attach(vec![("read_only", scalar("/work"), 1)]),
                attach(vec![("read_only", scalar("/work"), 1)]),
            ],
            SpawnDirs::new(Some(PathBuf::from("/work")), Vec::new()),
        );
        assert_eq!(rp.fs, vec![fs_entry("/work", FsMode::ReadWrite)]);
    }

    // --- §6 read-only carve-outs inside the read-write union (ADR-0015) -----

    /// Compose with structural dirs that include read-only carve-outs.
    fn compose_with_carveouts(
        levels: Vec<SandboxPolicy>,
        working_dir: Option<&str>,
        granted: &[&str],
        carveouts: &[&str],
    ) -> ResolvedPolicy {
        let dirs = SpawnDirs::new(
            working_dir.map(PathBuf::from),
            granted.iter().map(PathBuf::from).collect(),
        )
        .with_carveouts(carveouts.iter().map(PathBuf::from).collect());
        compose(&SandboxStack(levels), &dirs)
            .expect("valid policy")
            .expect("non-empty stack ⇒ Some")
    }

    #[test]
    fn backing_store_union_is_forced_read_write() {
        // The worktree union (working tree + backing store) is forced read-write by
        // the same structural mechanism, even though no policy names the store.
        let rp = compose_with_carveouts(
            vec![attach(vec![("network", scalar("none"), 1)])],
            Some("/work"),
            &["/scratch", "/store"],
            &[],
        );
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/scratch", FsMode::ReadWrite),
                fs_entry("/store", FsMode::ReadWrite),
                fs_entry("/work", FsMode::ReadWrite),
            ]
        );
    }

    #[test]
    fn carveouts_are_forced_read_only_inside_the_read_write_parent() {
        // THE SECURITY PROPERTY (ADR-0015 §6): the read-write store root is granted
        // read-write, but two subpaths are carved read-only — a
        // read-only island inside the read-write parent.
        let rp = compose_with_carveouts(
            vec![attach(vec![("network", scalar("none"), 1)])],
            None,
            &["/store"],
            &["/store/locked", "/store/sealed"],
        );
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/store", FsMode::ReadWrite),
                fs_entry("/store/locked", FsMode::ReadOnly),
                fs_entry("/store/sealed", FsMode::ReadOnly),
            ]
        );
    }

    #[test]
    fn carveout_survives_canonical_order_after_its_read_write_parent() {
        // The carve-out must be EMITTED after its read-write parent so a backend
        // with later-bind-wins semantics renders it read-only. The canonical `fs`
        // is sorted ancestor-before-descendant, so the parent precedes the carve-out
        // regardless of insertion order — assert the index relationship directly.
        let rp = compose_with_carveouts(
            vec![attach(vec![("network", scalar("none"), 1)])],
            None,
            &["/store"],
            &["/store/locked"],
        );
        let parent = rp
            .fs
            .iter()
            .position(|(p, _)| p == Path::new("/store"))
            .expect("rw parent present");
        let carveout = rp
            .fs
            .iter()
            .position(|(p, _)| p == Path::new("/store/locked"))
            .expect("ro carve-out present");
        assert!(
            parent < carveout,
            "the read-write parent must precede its read-only carve-out so a \
             later-bind-wins backend renders the island read-only: fs = {:?}",
            rp.fs
        );
        assert_eq!(rp.fs[parent].1, FsMode::ReadWrite);
        assert_eq!(rp.fs[carveout].1, FsMode::ReadOnly);
    }

    #[test]
    fn carveout_overrides_a_policy_that_made_the_subpath_read_write() {
        // Even if a policy explicitly grants the carve-out subpath read-write, the
        // structural carve-out forces it read-only (it runs after the meet, §6) — a
        // confined caller cannot widen a carve-out by naming it read-write.
        let rp = compose_with_carveouts(
            vec![attach(vec![("read_write", list(&["/store/locked"]), 1)])],
            None,
            &["/store"],
            &["/store/locked"],
        );
        assert_eq!(rp.fs[0], fs_entry("/store", FsMode::ReadWrite));
        assert_eq!(rp.fs[1], fs_entry("/store/locked", FsMode::ReadOnly));
    }

    #[test]
    fn no_carveouts_leaves_the_union_fully_read_write() {
        // An empty carve-out list (the non-worktree shape) forces nothing
        // read-only: the structural grant is the plain read-write union.
        let rp = compose_with_carveouts(
            vec![attach(vec![("network", scalar("none"), 1)])],
            Some("/work"),
            &["/store"],
            &[],
        );
        assert!(rp.fs.iter().all(|(_, m)| *m == FsMode::ReadWrite));
    }

    // --- order independence -------------------------------------------------

    #[test]
    fn composition_is_order_independent() {
        // The meet is commutative: swapping the chain order yields the same policy.
        let a = attach(vec![
            ("network", scalar("host"), 1),
            ("read_write", scalar("/a"), 2),
        ]);
        let b = attach(vec![
            ("network", scalar("loopback"), 1),
            ("read_only", scalar("/a"), 2),
        ]);
        let forward = compose_ok(vec![a.clone(), b.clone()]);
        let backward = compose_ok(vec![b, a]);
        assert_eq!(forward, backward);
        assert_eq!(forward.network, NetworkMode::Loopback);
        assert_eq!(forward.fs, vec![fs_entry("/a", FsMode::ReadOnly)]);
    }

    // --- the published key vocabulary (§4) ---------------------------------

    #[test]
    fn settings_keys_is_the_sorted_vocabulary_the_validator_enforces() {
        // The published list, by name and in sorted order (the sibling crates pin
        // theirs the same way).
        assert_eq!(settings_keys(), vec!["network", "read_only", "read_write"]);

        // …and it is a view of the *same* vocabulary `LevelPolicy::validate`
        // enforces, not a second hand-maintained copy of it: every published key is
        // one an attachment may declare, and a key the list omits is rejected. The
        // probe value `"none"` is both a legal `network` mode (§4.1) and a legal
        // path string (§4.2), so one fixture serves all three keys without the test
        // knowing which axis it is on.
        for key in settings_keys() {
            let stack = SandboxStack(vec![attach(vec![(key, scalar("none"), 1)])]);
            assert_eq!(
                validate(&stack),
                Ok(()),
                "published key `{key}` is rejected"
            );
        }
        // The unpublished side: the removed `enforcement` (§5), a near-miss of a
        // published key in the two shapes drift takes (case, separator), and the
        // degenerate empty key.
        for key in ["enforcement", "NETWORK", "read-only", "xyzzy", ""] {
            let stack = SandboxStack(vec![attach(vec![(key, scalar("none"), 4)])]);
            let err = validate(&stack).expect_err("unpublished key");
            assert!(
                err.message().contains(&format!("unknown setting `{key}`")),
                "{}",
                err.message()
            );
            assert_eq!(err.line(), 4);
        }
    }

    // --- validation errors (§6) --------------------------------------------

    #[test]
    fn unknown_key_is_a_policy_error_with_a_hint() {
        let err = compose(
            &SandboxStack(vec![attach(vec![("netwrok", scalar("none"), 7)])]),
            &SpawnDirs::default(),
        )
        .expect_err("unknown key");
        assert!(
            err.message().contains("unknown setting"),
            "{}",
            err.message()
        );
        assert!(
            err.message().contains("did you mean `network`"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 7);
    }

    #[test]
    fn enforcement_key_is_an_unknown_key() {
        // ADR-0011 §5 removed `enforcement` from the DSL, so it is just an unknown
        // key here (a load-time PolicyError).
        let err = compose(
            &SandboxStack(vec![attach(vec![("enforcement", scalar("required"), 3)])]),
            &SpawnDirs::default(),
        )
        .expect_err("enforcement is unknown");
        assert!(
            err.message().contains("unknown setting `enforcement`"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 3);
    }

    #[test]
    fn a_repeated_network_is_a_policy_error() {
        // `network` is a single mode (§4.1), so it is NOT in `REPEATABLE_KEYS`: a
        // second line can only ever have meant an override, and find-first would
        // keep `none` and leave the OPEN `host` unapplied in silence. The fault
        // names the key, the line to delete, and the line that already set it.
        let err = compose(
            &SandboxStack(vec![attach(vec![
                ("read_only", scalar("/usr/lib/afkd/skills"), 2),
                ("network", scalar("none"), 3),
                ("read_write", scalar("@{run:scratch_dir}"), 4),
                ("network", scalar("host"), 6),
            ])]),
            &SpawnDirs::default(),
        )
        .expect_err("a repeated network is a load-time fault");
        assert_eq!(
            err.message(),
            "setting `network` is set more than once (line 3 already set it); keep one"
        );
        assert_eq!(err.line(), 6, "the repeat's line — the one to delete");
    }

    #[test]
    fn a_repeated_read_write_still_composes() {
        // The declared half of the same rule on the same block: the fs grants ARE
        // declaration lists (§4.2), so an operator may split them one per line and
        // every grant lands in the composed policy — including a wide/unicode path.
        let rp = compose_ok(vec![attach(vec![
            ("read_only", scalar("/usr/lib/afkd/skills"), 2),
            ("network", scalar("none"), 3),
            ("read_write", scalar("/srv/afkd/runs"), 4),
            ("read_write", scalar("/home/dev/Ünïcødé 空間/📦"), 5),
        ])]);
        assert_eq!(rp.network, NetworkMode::None);
        assert_eq!(
            rp.fs,
            vec![
                fs_entry("/home/dev/Ünïcødé 空間/📦", FsMode::ReadWrite),
                fs_entry("/srv/afkd/runs", FsMode::ReadWrite),
                fs_entry("/usr/lib/afkd/skills", FsMode::ReadOnly),
            ]
        );
    }

    #[test]
    fn bad_network_value_is_a_policy_error() {
        let err = compose(
            &SandboxStack(vec![attach(vec![("network", scalar("vpn"), 4)])]),
            &SpawnDirs::default(),
        )
        .expect_err("bad network");
        assert!(
            err.message().contains("unknown `network` mode `vpn`"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 4);
    }

    #[test]
    fn non_string_path_is_a_policy_error() {
        // A `read_write` with no usable string value (a bare flag entry) is a
        // non-string-path fault.
        let bad = SandboxPolicy::new(SettingsTree::from_entries(vec![SettingsEntry {
            key: "read_write".into(),
            line: 5,
            value: None,
            block: None,
        }]));
        let err =
            compose(&SandboxStack(vec![bad]), &SpawnDirs::default()).expect_err("non-string path");
        assert!(
            err.message().contains("expects one or more path values"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 5);
    }

    #[test]
    fn network_non_scalar_value_is_a_policy_error() {
        // `network` given a list (not a single value) is a malformed-intent fault.
        let err = compose(
            &SandboxStack(vec![attach(vec![("network", list(&["a", "b"]), 8)])]),
            &SpawnDirs::default(),
        )
        .expect_err("network must be scalar");
        assert!(
            err.message().contains("expects a single value"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 8);
    }

    #[test]
    fn policy_error_display_includes_line() {
        let err = PolicyError::new("boom", 12);
        assert!(err.to_string().contains("line 12"));
        assert!(err.to_string().contains("boom"));
        let no_line = PolicyError::new("nope", 0);
        assert!(!no_line.to_string().contains("line"));
    }

    // --- the offline `validate` entry (§6, dirs-free) ----------------------

    #[test]
    fn validate_accepts_a_well_formed_stack_without_dirs() {
        // The hermetic load-time check: every level's intent keys are well-formed,
        // no SpawnDirs needed, no meet computed.
        let stack = SandboxStack(vec![
            attach(vec![
                ("network", scalar("host"), 1),
                ("read_write", scalar("/repo"), 2),
            ]),
            attach(vec![("read_only", list(&["/usr"]), 1)]),
        ]);
        assert_eq!(validate(&stack), Ok(()));
    }

    #[test]
    fn validate_rejects_a_malformed_intent_key_offline() {
        // A malformed level fails at load (with a source line) — including the
        // removed `enforcement`, which is just an unknown key (§5).
        let stack = SandboxStack(vec![attach(vec![("enforcement", scalar("required"), 9)])]);
        let err = validate(&stack).expect_err("enforcement is unknown");
        assert!(
            err.message().contains("unknown setting `enforcement`"),
            "{}",
            err.message()
        );
        assert_eq!(err.line(), 9);
    }

    #[test]
    fn validate_of_an_empty_stack_is_ok() {
        assert_eq!(validate(&SandboxStack::default()), Ok(()));
    }
}
