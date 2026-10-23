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
//!   an opaque [`afkd_lang::SettingsTree`] / [`SandboxStack`] and read nothing.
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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use afkd_engine::sandbox::{SandboxStack, SpawnDirs};
use afkd_lang::{SettingsTree, SettingsValue};

// Re-export the OS-free confinement data types the port deals in, so a backend
// depending on `afkd-sandbox` gets them (and the [`Confiner`] port) from one place.
// They live in `engine` (OS-free carriage, ADR-0011 §7).
pub use afkd_engine::sandbox::{ConfinementError, LaunchPlan};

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
/// with [`afkd_lang::has_context_ref`] and names no intent key, so it cannot fall out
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
            Some(SettingsValue::Scalar(s)) => afkd_lang::has_context_ref(s),
            Some(SettingsValue::List(values)) => {
                values.iter().any(|v| afkd_lang::has_context_ref(v))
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

    // Candidate paths: the union of every declared prefix across the set levels. No
    // level set fs ⇒ no candidate ⇒ the secure default, an empty grant (structural dirs
    // added afterwards).
    let candidates: BTreeSet<&PathBuf> = set
        .iter()
        .flat_map(|grant| grant.iter().map(|(path, _)| path))
        .collect();

    // Pointwise meet at each candidate path across ALL set levels, folded from ⊤
    // (read-write). A level granting "none" at `path` (`None`) collapses the meet to
    // none; the path drops out entirely (the §4.2 disjoint footgun).
    candidates
        .into_iter()
        .filter_map(|path| {
            set.iter()
                .try_fold(FsMode::ReadWrite, |mode, grant| {
                    Some(mode.min(level_access(grant, path)?))
                })
                .map(|mode| (path.clone(), mode))
        })
        .collect()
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
        // A declared prefix covers `path` when it is an ancestor-or-equal of it,
        // component-wise (ADR-0011 §4.2 prefix semantics).
        .filter(|(prefix, _)| path.starts_with(prefix))
        // Longest matching prefix wins (most specific); tie-break is impossible
        // since paths in a level's grant are distinct.
        .max_by_key(|(prefix, _)| prefix.components().count())
        .map(|(_, mode)| *mode)
}

/// Late-bind any deferred `@{run:KEY}` path in the composed `fs` map against the run's
/// context map (ADR-0011 §4.3): a `read_only`/`read_write` path naming a context key
/// (`@{run:scratch_dir}`, …) survives the config const pass as a literal (`Reserved`), so
/// the meet keys it on that literal `PathBuf`; here we rewrite that key to the resolved
/// path, preserving its [`FsMode`]. A path carrying **no** ref is untouched, so the common
/// (and empty-`context`) case is byte-for-byte unchanged. Ancestor-before-descendant
/// order is re-established by the `BTreeMap` on re-insert.
///
/// The interpolation itself is [`afkd_lang::bind_run_context`] — the **one**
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
        .filter(|p| afkd_lang::has_context_ref(&p.to_string_lossy()))
        .cloned()
        .collect();
    for key in deferred {
        let literal = key.to_string_lossy();
        let resolved = afkd_lang::bind_run_context(&literal, context)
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
    use afkd_engine::sandbox::SandboxPolicy;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};

    /// Build a sandbox attachment from `(key, value, line)` entries; a `None` value is
    /// a bare, value-less line.
    fn level(entries: &[(&str, Option<SettingsValue>, usize)]) -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(
            entries
                .iter()
                .map(|(key, value, line)| SettingsEntry {
                    key: key.to_string(),
                    line: *line,
                    value: value.clone(),
                    block: None,
                })
                .collect(),
        ))
    }

    /// Build a sandbox attachment from `(key, value, line)` entries.
    fn attach(entries: Vec<(&str, SettingsValue, usize)>) -> SandboxPolicy {
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(k, v, l)| (k, Some(v), l))
            .collect();
        level(&entries)
    }

    fn scalar(v: &str) -> SettingsValue {
        SettingsValue::Scalar(v.into())
    }

    fn list(items: &[&str]) -> SettingsValue {
        SettingsValue::List(items.iter().map(|s| s.to_string()).collect())
    }

    /// The structural dirs and run context of one spawn.
    fn dirs(
        working_dir: Option<&str>,
        granted: &[&str],
        carveouts: &[&str],
        context: &[(&str, &str)],
    ) -> SpawnDirs {
        SpawnDirs::new(
            working_dir.map(PathBuf::from),
            granted.iter().map(PathBuf::from).collect(),
        )
        .with_carveouts(carveouts.iter().map(PathBuf::from).collect())
        .with_context(
            context
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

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
    fn compose_meets_every_level() {
        use FsMode::{ReadOnly as Ro, ReadWrite as Rw};
        type Case = (
            &'static str,
            Vec<SandboxPolicy>,
            SpawnDirs,
            NetworkMode,
            Vec<(&'static str, FsMode)>,
        );
        let none = || dirs(None, &[], &[], &[]);
        let work = || dirs(Some("/work"), &[], &[], &[]);
        let net = |mode: &str| attach(vec![("network", scalar(mode), 1)]);
        let rw = |path: &str| attach(vec![("read_write", scalar(path), 1)]);
        let ro = |path: &str| attach(vec![("read_only", scalar(path), 1)]);
        let scratch = "/home/u/.local/state/afkd/runs/build/RUN_ID";
        let literal = "/srv/déploiement/acme repo";
        // (label, levels outer to inner, the spawn's dirs, composed network, composed
        // fs in canonical order). The meet is commutative and the structural forcing
        // runs after it, so every row also composes the same with its levels reversed.
        let cases: Vec<Case> = vec![
            (
                "one level is a no-op reduction that still forces the working dir",
                vec![attach(vec![
                    ("network", scalar("host"), 1),
                    ("read_write", scalar("/repo"), 2),
                ])],
                work(),
                NetworkMode::Host,
                vec![("/repo", Rw), ("/work", Rw)],
            ),
            // §4.1: the min over the levels that set the axis.
            (
                "host meets none",
                vec![net("host"), net("none")],
                none(),
                NetworkMode::None,
                vec![],
            ),
            (
                "a child cannot escalate past its parent",
                vec![net("loopback"), net("host")],
                none(),
                NetworkMode::Loopback,
                vec![],
            ),
            (
                "a level silent on network inherits",
                vec![net("host"), rw("/x")],
                none(),
                NetworkMode::Host,
                vec![("/x", Rw)],
            ),
            (
                "network unset everywhere is the secure default",
                vec![rw("/a"), rw("/a")],
                none(),
                NetworkMode::None,
                vec![("/a", Rw)],
            ),
            // §4.2: the pointwise meet of the per-level access functions.
            (
                "both axes meet at once, so a child cannot upgrade ro",
                vec![
                    attach(vec![
                        ("network", scalar("host"), 1),
                        ("read_write", scalar("/a"), 2),
                    ]),
                    attach(vec![
                        ("network", scalar("loopback"), 1),
                        ("read_only", scalar("/a"), 2),
                    ]),
                ],
                none(),
                NetworkMode::Loopback,
                vec![("/a", Ro)],
            ),
            (
                "narrowing to a subtree drops the parent",
                vec![rw("/a"), rw("/a/b")],
                none(),
                NetworkMode::None,
                vec![("/a/b", Rw)],
            ),
            (
                "a level silent on fs inherits",
                vec![rw("/a"), net("none")],
                none(),
                NetworkMode::None,
                vec![("/a", Rw)],
            ),
            (
                "disjoint grants meet to empty",
                vec![rw("/a"), rw("/b")],
                none(),
                NetworkMode::None,
                vec![],
            ),
            (
                "within a level the most specific prefix wins",
                vec![attach(vec![
                    ("read_write", scalar("/a"), 1),
                    ("read_only", scalar("/a/b"), 2),
                ])],
                none(),
                NetworkMode::None,
                vec![("/a", Rw), ("/a/b", Ro)],
            ),
            (
                "across levels the most specific prefix clamps the subtree",
                vec![rw("/a"), ro("/a/b")],
                none(),
                NetworkMode::None,
                vec![("/a/b", Ro)],
            ),
            (
                "three levels compose pointwise",
                vec![rw("/a"), rw("/a"), ro("/a/b")],
                none(),
                NetworkMode::None,
                vec![("/a/b", Ro)],
            ),
            (
                "a list of paths",
                vec![attach(vec![
                    ("read_write", list(&["/a", "/b"]), 1),
                    ("read_only", scalar("/c"), 2),
                ])],
                none(),
                NetworkMode::None,
                vec![("/a", Rw), ("/b", Rw), ("/c", Ro)],
            ),
            // The fs grants are declaration lists, so a repeated line adds to them.
            (
                "a repeated read_write adds every grant",
                vec![attach(vec![
                    ("read_only", scalar("/usr/lib/afkd/skills"), 2),
                    ("network", scalar("none"), 3),
                    ("read_write", scalar("/srv/afkd/runs"), 4),
                    ("read_write", scalar("/home/dev/Ünïcødé 空間/📦"), 5),
                ])],
                none(),
                NetworkMode::None,
                vec![
                    ("/home/dev/Ünïcødé 空間/📦", Rw),
                    ("/srv/afkd/runs", Rw),
                    ("/usr/lib/afkd/skills", Ro),
                ],
            ),
            (
                "a value-less line beside a valued one contributes nothing",
                vec![level(&[
                    ("read_write", None, 2),
                    ("read_write", Some(scalar("/srv/déploiement")), 3),
                ])],
                none(),
                NetworkMode::None,
                vec![("/srv/déploiement", Rw)],
            ),
            // §4.3: the structural dirs are forced read-write after the meet, never
            // narrowable, whatever the meet made of them.
            (
                "only network set leaves just the structural dirs",
                vec![net("host"), net("host")],
                work(),
                NetworkMode::Host,
                vec![("/work", Rw)],
            ),
            (
                "the working dir and the backing store union are forced read-write",
                vec![net("none")],
                dirs(Some("/work"), &["/scratch", "/store"], &[], &[]),
                NetworkMode::None,
                vec![("/scratch", Rw), ("/store", Rw), ("/work", Rw)],
            ),
            (
                "a structural dir the meet made none",
                vec![rw("/a"), rw("/b")],
                work(),
                NetworkMode::None,
                vec![("/work", Rw)],
            ),
            (
                "a structural dir the meet made read-only",
                vec![ro("/work"), ro("/work")],
                work(),
                NetworkMode::None,
                vec![("/work", Rw)],
            ),
            // ADR-0015 §6: read-only islands inside the read-write store, after their
            // parent in canonical order so a later-bind-wins backend renders them so.
            (
                "carve-outs are read-only inside their read-write parent",
                vec![net("none")],
                dirs(None, &["/store"], &["/store/locked", "/store/sealed"], &[]),
                NetworkMode::None,
                vec![("/store", Rw), ("/store/locked", Ro), ("/store/sealed", Ro)],
            ),
            (
                "a policy naming a carve-out read-write cannot widen it",
                vec![attach(vec![("read_write", list(&["/store/locked"]), 1)])],
                dirs(None, &["/store"], &["/store/locked"], &[]),
                NetworkMode::None,
                vec![("/store", Rw), ("/store/locked", Ro)],
            ),
            // §4.3: a deferred `@{run:KEY}` path late-binds against the run context.
            (
                "a deferred scratch ref resolves to the run's dir",
                vec![rw("@{run:scratch_dir}")],
                dirs(None, &[], &[], &[("scratch_dir", scratch)]),
                NetworkMode::None,
                vec![(scratch, Rw)],
            ),
            (
                "a ref inside a composite path interpolates",
                vec![attach(vec![
                    ("read_only", scalar("@{run:scratch_dir}/cache"), 2),
                    ("read_write", scalar("@{run:scratch_dir}/@{run:name}"), 3),
                ])],
                dirs(
                    None,
                    &[],
                    &[],
                    &[("scratch_dir", "/runs/svc/RUN_ID"), ("name", "RUN_ID")],
                ),
                NetworkMode::None,
                vec![
                    ("/runs/svc/RUN_ID/RUN_ID", Rw),
                    ("/runs/svc/RUN_ID/cache", Ro),
                ],
            ),
            (
                "a plain path is untouched under a context",
                vec![rw("/repo")],
                dirs(None, &[], &[], &[("scratch_dir", "/runs/svc/RUN_ID")]),
                NetworkMode::None,
                vec![("/repo", Rw)],
            ),
            (
                "every line of both keys folds, a run path among them",
                vec![attach(vec![
                    ("read_only", scalar("/usr"), 1),
                    ("read_write", list(&[literal, "/var/tmp/acme"]), 2),
                    ("read_only", list(&["/etc/ssl", "/nix/store"]), 3),
                    ("read_write", scalar("@{run:scratch_dir}"), 4),
                ])],
                dirs(None, &[], &[], &[("scratch_dir", scratch)]),
                NetworkMode::None,
                vec![
                    ("/etc/ssl", Ro),
                    (scratch, Rw),
                    ("/nix/store", Ro),
                    (literal, Rw),
                    ("/usr", Ro),
                    ("/var/tmp/acme", Rw),
                ],
            ),
        ];
        for (label, levels, dirs, network, fs) in cases {
            let expected = ResolvedPolicy {
                network,
                fs: fs.into_iter().map(|(p, m)| (PathBuf::from(p), m)).collect(),
            };
            let reversed: Vec<_> = levels.iter().rev().cloned().collect();
            for stack in [levels, reversed] {
                let composed = compose(&SandboxStack(stack), &dirs).expect(label);
                assert_eq!(composed.as_ref(), Some(&expected), "{label}");
            }
        }
    }

    #[test]
    fn invalid_policies_name_key_and_line() {
        type Case = (
            &'static str,
            SandboxPolicy,
            SpawnDirs,
            &'static str,
            usize,
            bool,
        );
        // (label, the one level, the spawn's dirs, the error as shown, its line, and
        // whether the offline `validate` refuses it too — a missing run-context key
        // is a spawn-time fault, so it validates clean).
        let cases: Vec<Case> = vec![
            (
                "a run path the context cannot resolve fails closed",
                attach(vec![("read_write", scalar("@{run:scratch_dir}"), 2)]),
                dirs(None, &[], &[], &[]),
                "invalid sandbox policy: sandbox path: run-context key `scratch_dir` has no \
                 value for this run",
                0,
                false,
            ),
            (
                "a path key no occurrence of which carries a value",
                level(&[("read_write", None, 2), ("read_write", None, 3)]),
                SpawnDirs::default(),
                "invalid sandbox policy (line 2): setting `read_write` expects one or more \
                 path values",
                2,
                true,
            ),
            (
                "an unknown key, with a hint",
                attach(vec![("netwrok", scalar("none"), 7)]),
                SpawnDirs::default(),
                "invalid sandbox policy (line 7): unknown setting `netwrok`; did you mean \
                 `network`?",
                7,
                true,
            ),
            // `network` is a single mode, so a second line could only have meant an
            // override that find-first would leave unapplied in silence.
            (
                "a repeated network",
                attach(vec![
                    ("read_only", scalar("/usr/lib/afkd/skills"), 2),
                    ("network", scalar("none"), 3),
                    ("read_write", scalar("@{run:scratch_dir}"), 4),
                    ("network", scalar("host"), 6),
                ]),
                SpawnDirs::default(),
                "invalid sandbox policy (line 6): setting `network` is set more than once \
                 (line 3 already set it); keep one",
                6,
                true,
            ),
            (
                "a bad network mode",
                attach(vec![("network", scalar("vpn"), 4)]),
                SpawnDirs::default(),
                "invalid sandbox policy (line 4): unknown `network` mode `vpn` (expected one \
                 of none, loopback, host)",
                4,
                true,
            ),
            (
                "a list for network",
                attach(vec![("network", list(&["a", "b"]), 8)]),
                SpawnDirs::default(),
                "invalid sandbox policy (line 8): setting `network` expects a single value",
                8,
                true,
            ),
        ];
        for (label, attachment, dirs, shown, line, offline) in cases {
            let stack = SandboxStack(vec![attachment]);
            let err = compose(&stack, &dirs).expect_err(label);
            assert_eq!(err.to_string(), shown, "{label}");
            // The message the load error carries is the shown text inside its frame.
            assert!(shown.ends_with(&format!(": {}", err.message())), "{label}");
            assert_eq!(err.line(), line, "{label}");
            let expected = if offline { Err(err) } else { Ok(()) };
            assert_eq!(validate(&stack), expected, "{label}");
        }
    }

    #[test]
    fn names_run_path_reads_every_declaration() {
        // The disclosure `doctor` prints must not depend on WHERE the reference was
        // written, and reads the declaration, not the composed grant.
        let cases: Vec<(&str, Vec<SandboxPolicy>, bool)> = vec![
            (
                "the sole read_write line",
                vec![attach(vec![
                    ("network", scalar("none"), 1),
                    ("read_write", scalar("@{run:scratch_dir}"), 2),
                ])],
                true,
            ),
            (
                "the list form beside a literal",
                vec![attach(vec![(
                    "read_write",
                    list(&["@{run:scratch_dir}", "/srv/data"]),
                    2,
                )])],
                true,
            ),
            (
                "a composite subpath",
                vec![attach(vec![(
                    "read_only",
                    scalar("@{run:scratch_dir}/logs"),
                    2,
                )])],
                true,
            ),
            (
                "a run-name leaf",
                vec![attach(vec![(
                    "read_write",
                    scalar("/var/tmp/@{run:name}"),
                    2,
                )])],
                true,
            ),
            (
                "only the inner level names one",
                vec![
                    attach(vec![("network", scalar("none"), 1)]),
                    attach(vec![("read_write", scalar("@{run:scratch_dir}"), 2)]),
                ],
                true,
            ),
            // The outer level grants nothing there, so the meet drops the run path, but
            // it was still checked against the stand-in.
            (
                "a reference the meet eliminates",
                vec![
                    attach(vec![("read_only", scalar("/srv/repo"), 1)]),
                    attach(vec![("read_write", scalar("@{run:scratch_dir}"), 2)]),
                ],
                true,
            ),
            (
                "literals only",
                vec![attach(vec![
                    ("network", scalar("none"), 1),
                    ("read_write", scalar("/srv/repo"), 2),
                    (
                        "read_only",
                        list(&["/usr", "/etc", "/tmp/@run-not-a-ref"]),
                        3,
                    ),
                ])],
                false,
            ),
            ("an empty stack", vec![], false),
        ];
        for (label, levels, expected) in cases {
            assert_eq!(names_run_path(&SandboxStack(levels)), expected, "{label}");
        }
    }
}
