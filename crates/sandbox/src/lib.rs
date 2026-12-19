//! afkd's sandbox policy algebra (ADR-0011): the canonical [`ResolvedPolicy`], [`compose`]
//! (validate the intent keys, bind the run paths, take the per-axis meet, force the
//! granted dirs read-write with their read-only carve-outs and paths, and note the
//! working dir no grant reaches), and the [`Confiner`] port backends implement. The only
//! key-aware code below `system`, it names no isolation backend and does no I/O, so the
//! spawn chokepoint and the offline `validate` share one definition of the law.
//!
//! The invariant: every sandbox attachment is a ceiling for everything nested inside it,
//! and the effective policy at a spawn is the meet of every attachment in its chain, so
//! composition can only restrict, never widen. The meet is per axis, commutative and
//! associative, so the stack's order serves only diagnostics. The axes are the network,
//! the filesystem grant, the memory and swap ceilings, and `env`, the names of the
//! daemon's environment variables a confined process may be given.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use afkd_engine::sandbox::{SandboxPolicy, SandboxStack, SpawnDirs};
use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};

// Re-exported so a backend gets the port's data types from one place.
pub use afkd_engine::sandbox::{ConfinementError, LaunchPlan};
pub use afkd_lang::{
    is_loopback, parse_network_entry, Destination, EntryHost, EntryPort, NetworkEntry,
};

/// The `network` intent key: a list of `name:port` entries.
const KEY_NETWORK: &str = "network";
/// The `read_only` intent key: a list of paths to bind read-only.
const KEY_READ_ONLY: &str = "read_only";
/// The `read_write` intent key: a list of paths to bind read-write.
const KEY_READ_WRITE: &str = "read_write";
/// The `memory` ceiling key: a size such as `"8G"` ([`afkd_lang::parse_size`]).
const KEY_MEMORY: &str = "memory";
/// The `swap` ceiling key, a size as `memory` is.
const KEY_SWAP: &str = "swap";
/// The `env` intent key: a list of the names of the daemon's environment variables a
/// confined process may be given.
const KEY_ENV: &str = "env";

/// The intent keys an attachment may declare; anything else is an unknown-key
/// [`PolicyError`].
const ALLOWED_KEYS: &[&str] = &[
    KEY_NETWORK,
    KEY_READ_ONLY,
    KEY_READ_WRITE,
    KEY_ENV,
    KEY_MEMORY,
    KEY_SWAP,
];

/// The intent keys an attachment may declare more than once: the two fs grants, which
/// accumulate. A second `network` is a fault, since keeping the first would silently drop
/// the tighter of the two.
const REPEATABLE_KEYS: &[&str] = &[KEY_READ_ONLY, KEY_READ_WRITE];

/// The argument that opens a list in [`Network::to_args`].
const LIST_FLAG: &str = "--list";

/// The afkd command a confiner starts a sandbox with a network through, ahead of its own
/// launcher (ADR-0084): `afkd jail-net <network> -- <program> …`, the network as
/// [`Network::to_args`] writes it.
pub const NET_LAUNCHER: &str = "jail-net";

/// The afkd command a confined `ssh` reaches a listed name through, as its `ProxyCommand`:
/// `afkd jail-connect HOST PORT`.
pub const NET_CONNECTOR: &str = "jail-connect";

/// The variable a listed `afkd jail-net --nest` gives its confined child: the number of the
/// control socket the child registers a nested launcher on (ADR-0084 §4).
pub const JAIL_NET_CONTROL: &str = "AFKD_JAIL_NET_CONTROL";

/// The variable that tells a confined child its own network, as [`Network::to_env_value`]
/// writes it, so a confiner inside the jail can tell a spawn that reaches no more.
pub const JAIL_NET: &str = "AFKD_JAIL_NET";

/// The variables a listed launcher sets on its child so its clients reach the proxy: the
/// ones a confiner inside the jail carries on to a spawn that nests under the same proxy,
/// since the spawn chokepoint clears a confined child's environment.
pub const JAIL_PROXY_VARIABLES: [&str; 11] = [
    "AFKD_SANDBOX_PROXY",
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "NODE_USE_ENV_PROXY",
    "GIT_SSH_COMMAND",
];

/// The composed network of a policy: what every level that sets `network` lets through. An
/// endpoint is reached only when there is at least one list and every list names it, so a
/// nested sandbox can only narrow its parent's, and with no list at all nothing is reached.
/// The lists are kept in a canonical order, each sorted and without repeats, so the meet's
/// order does not show in the result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Network {
    /// The entries of each level that set `network`.
    pub lists: Vec<Vec<NetworkEntry>>,
}

impl Network {
    /// The network the levels' `lists` meet to, in canonical order.
    #[must_use]
    pub fn of(lists: Vec<Vec<NetworkEntry>>) -> Self {
        let mut lists: Vec<Vec<NetworkEntry>> = lists
            .into_iter()
            .map(|mut list| {
                list.sort_by_key(ToString::to_string);
                list.dedup();
                list
            })
            .collect();
        lists.sort_by_cached_key(|list| list.iter().map(ToString::to_string).collect::<Vec<_>>());
        lists.dedup();
        Self { lists }
    }

    /// Whether a connection to `destination` at `port` is let through: every list names it.
    #[must_use]
    pub fn allows(&self, destination: &Destination, port: u16) -> bool {
        !self.lists.is_empty()
            && self
                .lists
                .iter()
                .all(|list| list.iter().any(|entry| entry.allows(destination, port)))
    }

    /// Whether nothing at all is let through: no list, or a list with no entry.
    #[must_use]
    pub fn reaches_nothing(&self) -> bool {
        self.lists.is_empty() || self.lists.iter().any(Vec::is_empty)
    }

    /// The network as arguments: `--list` opening each list, then its entries as written.
    #[must_use]
    pub fn to_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for list in &self.lists {
            args.push(LIST_FLAG.to_owned());
            args.extend(list.iter().map(ToString::to_string));
        }
        args
    }

    /// The network [`Network::to_args`] wrote.
    ///
    /// # Errors
    ///
    /// The entry that is not one, or an entry before the first `--list`, as a message.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let mut lists: Vec<Vec<NetworkEntry>> = Vec::new();
        for arg in args {
            if arg == LIST_FLAG {
                lists.push(Vec::new());
                continue;
            }
            let entry =
                parse_network_entry(arg).map_err(|err| format!("network entry `{arg}`: {err}"))?;
            match lists.last_mut() {
                Some(list) => list.push(entry),
                None => {
                    return Err(format!(
                        "network entry `{arg}` comes before any {LIST_FLAG}"
                    ))
                }
            }
        }
        Ok(Self::of(lists))
    }

    /// The network as one environment value: [`Network::to_args`] joined by spaces.
    #[must_use]
    pub fn to_env_value(&self) -> String {
        self.to_args().join(" ")
    }

    /// The network [`Network::to_env_value`] wrote: the value split on whitespace, then
    /// [`Network::from_args`].
    ///
    /// # Errors
    ///
    /// As [`Network::from_args`].
    pub fn from_env_value(value: &str) -> Result<Self, String> {
        let args: Vec<String> = value.split_whitespace().map(str::to_owned).collect();
        Self::from_args(&args)
    }
}

/// The per-path filesystem privilege of a composed policy, `ReadOnly < ReadWrite`, with a
/// path absent from [`ResolvedPolicy::fs`] as the invisible bottom. The meet of two
/// present modes is [`Ord::min`], with an absent one the path drops out; the variant
/// order must not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FsMode {
    /// Visible but not writable (`read_only`).
    ReadOnly,
    /// Visible and writable (`read_write`).
    ReadWrite,
}

/// A composed, validated, canonical policy, the output of [`compose`]. Deny by default:
/// any path absent from [`fs`](Self::fs) is invisible, and any of the daemon's environment
/// variables absent from [`env`](Self::env) is not passed on. `fs` already includes the
/// granted dirs forced read-write with their carve-outs and the read-only paths, sorted by
/// path with one entry per path, `network` is the meet of every list, and `env` the names
/// every level that sets it lists, sorted without repeats. The working dir is in `fs` only
/// as a grant reaches it; otherwise it is [`hidden_working_dir`](Self::hidden_working_dir).
///
/// The two ceilings are not the confiner's: the spawn chokepoint enforces them with a
/// cgroup of the child's own, so a backend ignores them. Nor is `env`, which names what the
/// child's environment may take from the daemon's, not what a backend binds or blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPolicy {
    /// The composed network.
    pub network: Network,
    /// The composed filesystem grant, `(path, mode)` sorted by path; any path absent is
    /// invisible.
    pub fs: Vec<(PathBuf, FsMode)>,
    /// The spawn's working dir when no `fs` entry is it or an ancestor of it: the spawn still
    /// starts there, and a backend puts an empty unwritable dir at that path, which shows
    /// only the paths `fs` grants under it.
    pub hidden_working_dir: Option<PathBuf>,
    /// The names of the daemon's environment variables passed on: those every level that
    /// sets `env` lists, none when no level sets it.
    pub env: Vec<String>,
    /// The composed memory ceiling in bytes, or `None` when no level sets one.
    pub memory: Option<u64>,
    /// The composed swap ceiling in bytes, or `None` when no level sets one.
    pub swap: Option<u64>,
}

impl ResolvedPolicy {
    /// Whether this policy grants everything `jail` grants: the same network, each of its paths
    /// at the same path with at least its mode, and each of its variables. A spawn inside a jail
    /// whose policy does needs no confinement of its own, since the jail around it already holds
    /// it to no more than that (ADR-0086 §2). The ceilings are not compared: the chokepoint holds
    /// a spawn to its own with a scope either way.
    #[must_use]
    pub fn grants_all_of(&self, jail: &Self) -> bool {
        let fs: BTreeMap<&Path, FsMode> = self
            .fs
            .iter()
            .map(|(path, mode)| (path.as_path(), *mode))
            .collect();
        self.network == jail.network
            && jail
                .fs
                .iter()
                .all(|(path, mode)| fs.get(path.as_path()).is_some_and(|ours| ours >= mode))
            && jail.env.iter().all(|name| self.env.contains(name))
    }
}

/// An attachment that failed intent validation: an unknown key, a bad `network` entry, an
/// `env` entry that is not a variable's name, a bad size or a non-string path, or at spawn
/// a `@{run:KEY}` path this run has no value for. The offline, load-time failure class but
/// for that last one, distinct from a backend's [`ConfinementError`] when a well-formed
/// policy cannot be honoured on this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError {
    /// Human-readable description of what is malformed.
    message: String,
    /// Source line the fault is about, `0` when there is none.
    line: usize,
}

impl PolicyError {
    /// Builds a policy error from a message and the source line it concerns.
    fn new(message: impl Into<String>, line: usize) -> Self {
        Self {
            message: message.into(),
            line,
        }
    }

    /// The diagnostic message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The source line the fault concerns (`0` when none).
    #[must_use]
    pub fn line(&self) -> usize {
        self.line
    }
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "invalid jail policy: {}", self.message)
        } else {
            write!(
                f,
                "invalid jail policy (line {}): {}",
                self.line, self.message
            )
        }
    }
}

impl std::error::Error for PolicyError {}

/// The OS-free confinement port a per-platform backend implements, turning a composed
/// [`ResolvedPolicy`] into a [`LaunchPlan`]. Fallible: a backend that cannot honour the
/// policy returns [`ConfinementError`] and the chokepoint fails the spawn closed, never
/// under-confining. Fail-closed is the contract, not a setting.
pub trait Confiner: Send + Sync {
    /// Produces the [`LaunchPlan`] for a spawn under `policy`, or a [`ConfinementError`] when
    /// this backend cannot honour it. The granted dirs are already in `policy.fs`, and a
    /// working dir no grant reaches is `policy.hidden_working_dir`.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfinementError`] when this backend cannot honour `policy`.
    fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError>;

    /// The plan for a jail child, the `afkd jail-eval` process a jail's whole block runs in: as
    /// [`Confiner::confine`], except that a backend whose confinement starts a network launcher
    /// has it give the child a control socket, so the child's own spawns nest under the
    /// jail's filter (ADR-0084 §4). A backend with no such launcher plans as `confine` does,
    /// which the default is.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfinementError`] when this backend cannot honour `policy`.
    fn confine_jail_child(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
        self.confine(policy)
    }

    /// The files a jail child, and only a jail child, must reach read-only at their exact
    /// paths: the program it runs and the shared objects that program and this backend's
    /// launcher need to start inside the confinement. A backend whose confinement needs none
    /// gives none, as the default does.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfinementError`] when this backend cannot tell which files those are, so
    /// the jail child fails closed.
    fn jail_images(&self) -> Result<Vec<PathBuf>, ConfinementError> {
        Ok(Vec::new())
    }
}

/// Composes a containment [`SandboxStack`] into one [`ResolvedPolicy`]: validates every
/// attachment's intent keys and binds its `@{run:KEY}` paths against the run context, takes
/// the per-axis meet, then forces the [`SpawnDirs`] granted dirs read-write, with their
/// read-only carve-outs and paths. The working dir is forced nowhere: it is bound only as
/// the grant reaches it, and when no `fs` entry is it or an ancestor of it, it is the
/// result's [`hidden_working_dir`](ResolvedPolicy::hidden_working_dir). An empty stack is
/// `Ok(None)`, unsandboxed, with nothing forced, since with nothing denied there is nothing
/// to re-grant.
///
/// # Errors
///
/// A [`PolicyError`] if any attachment declares an unknown key or a non-repeatable one
/// twice, a bad `network` entry, an `env` entry that is not a variable's name, a size that
/// is not one, a value that is not a single string where one is expected, or a path key
/// with no path value; and, at line `0`, if a `@{run:KEY}` path names a key this run's
/// context has no value for.
pub fn compose(
    stack: &SandboxStack,
    dirs: &SpawnDirs,
) -> Result<Option<ResolvedPolicy>, PolicyError> {
    // Empty stack: unsandboxed.
    if stack.0.is_empty() {
        return Ok(None);
    }

    // The same intent check [`validate`] exposes offline: one law.
    let levels: Vec<LevelPolicy> = stack
        .0
        .iter()
        .map(|p| LevelPolicy::validate(p.policy(), Some(&dirs.context)))
        .collect::<Result<_, _>>()?;

    let network = meet_network(&levels);
    let mut fs = meet_fs(&levels);
    let env = meet_env(&levels);
    let memory = meet_ceiling(&levels, |l| l.memory);
    let swap = meet_ceiling(&levels, |l| l.swap);

    // After the meet, the granted dirs are forced read-write, never narrowable.
    force_structural_dirs(&mut fs, dirs);
    // The working dir is bound only as the grant reaches it; with no grant at or above it,
    // the backend shows it as an empty dir.
    let hidden_working_dir = dirs
        .working_dir
        .iter()
        .find(|working_dir| !fs.keys().any(|granted| working_dir.starts_with(granted)))
        .cloned();

    Ok(Some(ResolvedPolicy {
        network,
        fs: fs.into_iter().collect(),
        hidden_working_dir,
        env,
        memory,
        swap,
    }))
}

/// The stack a body's request runs under when the daemon holds its own `record` of the
/// scope's policy and the body sent its own stack, `sent`: the record's levels, then the
/// levels the body pushed, then one ceiling level, so [`compose`]'s meet only narrows what
/// the record grants.
///
/// A `sent` that starts with the record's levels pushed what follows them; any other `sent`
/// is taken as all pushed, so a body that rewrote the record's levels gets no credit for
/// them. An empty record is the pushed levels as they are, since nothing is granted for
/// them to widen, and no pushed levels are the record unchanged.
///
/// The ceiling pins each axis the record leaves unset, which a pushed level would otherwise
/// widen from nothing: `network []` when no record level sets a network, `env []` when none
/// sets an env, and, when none names a path, `read_write` of the scratch paths the record's
/// levels bind, bound against `context`. It sets nothing the record sets, so it never changes
/// what the record alone composes to.
///
/// # Errors
///
/// A [`PolicyError`] if a level of the record is malformed or names a `@{run:KEY}` path
/// `context` has no value for, or if the ceiling needs a path and the record binds no scratch
/// path.
pub fn narrowed(
    record: &SandboxStack,
    sent: &SandboxStack,
    context: &BTreeMap<String, String>,
) -> Result<SandboxStack, PolicyError> {
    let pushed = if sent.0.starts_with(&record.0) {
        &sent.0[record.0.len()..]
    } else {
        &sent.0[..]
    };
    let Some(innermost) = record.0.last() else {
        return Ok(SandboxStack(pushed.to_vec()));
    };
    if pushed.is_empty() {
        return Ok(record.clone());
    }
    let levels: Vec<LevelPolicy> = record
        .0
        .iter()
        .map(|level| LevelPolicy::validate(level.policy(), Some(context)))
        .collect::<Result<_, _>>()?;
    let mut entries = Vec::new();
    let mut pin = |key: &str, values: Vec<String>| {
        entries.push(SettingsEntry {
            key: key.to_owned(),
            line: 0,
            value: Some(SettingsValue::List(values)),
            block: None,
        });
    };
    if levels.iter().all(|level| level.network.is_none()) {
        pin(KEY_NETWORK, Vec::new());
    }
    if levels.iter().all(|level| level.env.is_none()) {
        pin(KEY_ENV, Vec::new());
    }
    if levels.iter().all(|level| level.fs.is_none()) {
        let scratch: Vec<String> = levels
            .iter()
            .flat_map(|level| &level.scratch)
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        if scratch.is_empty() {
            return Err(PolicyError::new(
                "the scope's policy names no path and binds no scratch dir to narrow within",
                0,
            ));
        }
        pin(KEY_READ_WRITE, scratch);
    }
    let mut ceiling = SandboxPolicy::new(SettingsTree::from_entries(entries));
    if let Some(name) = innermost.name() {
        ceiling = ceiling.named(name);
    }
    let mut stack = record.0.clone();
    stack.extend_from_slice(pushed);
    stack.push(ceiling);
    Ok(SandboxStack(stack))
}

/// Validates every attachment's intent keys in `stack` without the meet or any
/// [`SpawnDirs`]: the offline check the wiring and `validate` run, so a malformed policy
/// fails at load with a source line rather than at first spawn. A `@{run:KEY}` path is
/// left unbound, so a missing key is a spawn-time fault. An empty stack is well-formed.
///
/// # Errors
///
/// The first [`PolicyError`] any attachment raises.
pub fn validate(stack: &SandboxStack) -> Result<(), PolicyError> {
    for attachment in &stack.0 {
        LevelPolicy::validate(attachment.policy(), None)?;
    }
    Ok(())
}

/// The network a request afkd sends itself may use from inside a stack (§14.17): the list
/// of each attachment that sets `network`, with its place in the stack, so a refusal can
/// name its sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkLimit {
    /// Each attachment's list, with its index in the stack, outermost first.
    pub lists: Vec<(usize, Vec<NetworkEntry>)>,
    /// The index of the innermost attachment, which a refusal names when none sets
    /// `network`.
    pub innermost: usize,
}

impl NetworkLimit {
    /// `None` when every list lets `destination` at `port` through, else the index of the
    /// attachment that refuses it: the innermost one whose list does not name it, or the
    /// innermost attachment when no attachment sets `network`, which reaches nothing.
    #[must_use]
    pub fn refusal(&self, destination: &Destination, port: u16) -> Option<usize> {
        if self.lists.is_empty() {
            return Some(self.innermost);
        }
        self.lists
            .iter()
            .rev()
            .find(|(_, list)| !list.iter().any(|entry| entry.allows(destination, port)))
            .map(|(level, _)| *level)
    }
}

/// The network of `stack` for a request afkd sends itself (§14.17): the same lists
/// [`compose`] meets for a spawn. An empty stack is `Ok(None)`, unsandboxed. A
/// `@{run:KEY}` path is left unbound, since the network does not read it.
///
/// # Errors
///
/// The first [`PolicyError`] any attachment raises, as [`validate`] reports it.
pub fn network_limit(stack: &SandboxStack) -> Result<Option<NetworkLimit>, PolicyError> {
    let levels: Vec<LevelPolicy> = stack
        .0
        .iter()
        .map(|p| LevelPolicy::validate(p.policy(), None))
        .collect::<Result<_, _>>()?;
    let Some(innermost) = levels.len().checked_sub(1) else {
        return Ok(None);
    };
    let lists = levels
        .into_iter()
        .enumerate()
        .filter_map(|(index, level)| level.network.map(|list| (index, list)))
        .collect();
    Ok(Some(NetworkLimit { lists, innermost }))
}

/// Whether any attachment in `stack` declares a `@{run:KEY}` reference, for `doctor`'s
/// dry-run to say its run paths were checked against a stand-in. Key-blind, over every
/// value, and over the declarations rather than a composed grant.
#[must_use]
pub fn names_run_path(stack: &SandboxStack) -> bool {
    stack
        .0
        .iter()
        .any(|attachment| tree_names_run_path(attachment.policy()))
}

/// Whether any value anywhere in `tree` carries a `@{run:KEY}` reference.
fn tree_names_run_path(tree: &SettingsTree) -> bool {
    tree.entries().iter().any(|entry| {
        let in_value = match &entry.value {
            Some(SettingsValue::Scalar(s)) => afkd_lang::has_context_ref(s),
            Some(SettingsValue::List(values)) => {
                values.iter().any(|v| afkd_lang::has_context_ref(v))
            }
            Some(SettingsValue::Nil) | None => false,
        };
        in_value || entry.block.as_ref().is_some_and(tree_names_run_path)
    })
}

/// One attachment, validated and lifted to its per-axis contribution. An axis the level
/// did not set is ⊤ and ignored by the meet, so it inherits rather than clobbers.
struct LevelPolicy {
    /// The level's `network` entries, or `None` if it did not set the axis; `network []`
    /// is `Some` of none.
    network: Option<Vec<NetworkEntry>>,
    /// The level's declared fs prefixes, or `None` if it names no path, so it inherits. The
    /// scratch bind lowering adds to every sandbox alone is not naming a path. Lifted for a
    /// spawn, its `@{run:KEY}` paths are already bound, so they are concrete.
    fs: Option<Vec<(PathBuf, FsMode)>>,
    /// The scratch paths a level that names no path binds, read-write, bound like any run
    /// path so an unresolvable one fails closed. Empty for a level that names a path, whose
    /// `fs` already holds its scratch bind. [`meet_fs`] grants them when no level sets `fs`.
    scratch: Vec<PathBuf>,
    /// The level's `env` names, or `None` if it did not set the axis; `env []` is `Some`
    /// of none.
    env: Option<Vec<String>>,
    /// The level's `memory` ceiling in bytes, or `None` if it did not set one.
    memory: Option<u64>,
    /// The level's `swap` ceiling in bytes, or `None` if it did not set one.
    swap: Option<u64>,
}

impl LevelPolicy {
    /// Validates an attachment's opaque tree and lifts it, binding its `@{run:KEY}` paths
    /// against `context` when one is given: [`compose`] passes the run's, the offline
    /// [`validate`] none, which leaves every reference literal.
    fn validate(
        tree: &SettingsTree,
        context: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, PolicyError> {
        tree.reject_unknown(ALLOWED_KEYS, REPEATABLE_KEYS)
            .map_err(|e| PolicyError::new(e.problem, e.line))?;

        let network = network_entries(tree)?;
        let env = env_names(tree)?;

        let ro = string_list(tree, KEY_READ_ONLY)?;
        let rw = string_list(tree, KEY_READ_WRITE)?;
        let memory = size(tree, KEY_MEMORY)?;
        let swap = size(tree, KEY_SWAP)?;

        // A level sets fs iff it names a path: a `read_only` line, or a `read_write` one
        // other than the scratch bind lowering adds to every sandbox, which alone is not
        // naming one, so a level that has only it inherits the paths of the level it is in.
        // Within a naming level the most specific declared prefix wins. The scratch bind is
        // told before binding, while it is still the literal. Run paths are bound last, so
        // any intent fault outranks a missing run key.
        let names_a_path = !ro.is_empty() || rw.iter().any(|path| path != afkd_lang::SCRATCH_BIND);
        let ro = bind_run_paths(ro, context)?;
        let rw = bind_run_paths(rw, context)?;
        let (fs, scratch) = if names_a_path {
            (Some(resolve_level_fs(&ro, &rw)), Vec::new())
        } else {
            (None, rw.into_iter().map(PathBuf::from).collect())
        };

        Ok(Self {
            network,
            fs,
            scratch,
            env,
            memory,
            swap,
        })
    }
}

/// The `network` entries of a level, `None` when it sets none, `Some` of none for
/// `network []`. The language already refuses a bad entry, so this is the chokepoint's
/// own defence.
fn network_entries(tree: &SettingsTree) -> Result<Option<Vec<NetworkEntry>>, PolicyError> {
    let Some(entry) = tree.entries().iter().find(|e| e.key == KEY_NETWORK) else {
        return Ok(None);
    };
    tree.list(KEY_NETWORK)
        .iter()
        .map(|text| {
            parse_network_entry(text).map_err(|err| {
                PolicyError::new(format!("network entry `{text}`: {err}"), entry.line)
            })
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

/// The `env` names of a level, `None` when it sets none, `Some` of none for `env []`. The
/// language already refuses an entry that is not a variable's name, by the same rule, so
/// this is the chokepoint's own defence.
fn env_names(tree: &SettingsTree) -> Result<Option<Vec<String>>, PolicyError> {
    let Some(entry) = tree.entries().iter().find(|e| e.key == KEY_ENV) else {
        return Ok(None);
    };
    let names = tree.list(KEY_ENV);
    match names.iter().find(|name| !afkd_lang::is_env_name(name)) {
        Some(bad) => Err(PolicyError::new(
            format!("env entry `{bad}` is not an environment variable name"),
            entry.line,
        )),
        None => Ok(Some(names)),
    }
}

/// A size key's bytes, or `None` if absent; an error if it is not one size. The language
/// already refuses a bad size, so this is the chokepoint's own defence.
fn size(tree: &SettingsTree, key: &str) -> Result<Option<u64>, PolicyError> {
    match find_scalar(tree, key)? {
        None => Ok(None),
        Some((value, line)) => afkd_lang::parse_size(value).map(Some).ok_or_else(|| {
            PolicyError::new(
                format!("setting `{key}` expects a size such as `8G`, not `{value}`"),
                line,
            )
        }),
    }
}

/// A key's scalar value and line, or `None` if absent; an error if it is not a single
/// string.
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

/// A path-list key as string paths, a lone scalar as one, several lines concatenated in
/// source order. A value-less entry is a fault only when no occurrence carries a value.
fn string_list(tree: &SettingsTree, key: &str) -> Result<Vec<String>, PolicyError> {
    match tree.entries().iter().find(|e| e.key == key) {
        None => Ok(Vec::new()),
        Some(entry) => {
            let list = tree.list(key);
            if list.is_empty() {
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

/// Resolves one level's fs grant: each declaration by path, a later one of the same exact
/// path winning. Nested paths are both kept; [`level_access`] picks the most specific
/// prefix at evaluation, so `read_write "/a"` then `read_only "/a/b"` makes `/a/b`
/// read-only.
fn resolve_level_fs(read_only: &[String], read_write: &[String]) -> Vec<(PathBuf, FsMode)> {
    let mut map: BTreeMap<PathBuf, FsMode> = BTreeMap::new();
    // Same exact path resolves last-wins; different paths coexist.
    for p in read_only {
        map.insert(PathBuf::from(p), FsMode::ReadOnly);
    }
    for p in read_write {
        map.insert(PathBuf::from(p), FsMode::ReadWrite);
    }
    map.into_iter().collect()
}

/// The network meet: the lists of the levels that set the axis, which a connection must
/// all pass; with none set, nothing is reached.
fn meet_network(levels: &[LevelPolicy]) -> Network {
    Network::of(levels.iter().filter_map(|l| l.network.clone()).collect())
}

/// The env meet: the names every level that sets `env` lists, sorted without repeats; with
/// none set, none. A level silent on `env` inherits, as it does on the network and the paths.
fn meet_env(levels: &[LevelPolicy]) -> Vec<String> {
    let mut lists = levels.iter().filter_map(|l| l.env.as_deref());
    let Some(first) = lists.next() else {
        return Vec::new();
    };
    let mut names: BTreeSet<&String> = first.iter().collect();
    for list in lists {
        names.retain(|name| list.contains(name));
    }
    names.into_iter().cloned().collect()
}

/// A ceiling's meet: the min over the levels that set it, else `None`, so a nested
/// sandbox can only lower its parent's.
fn meet_ceiling(levels: &[LevelPolicy], axis: impl Fn(&LevelPolicy) -> Option<u64>) -> Option<u64> {
    levels.iter().filter_map(axis).min()
}

/// The filesystem meet: the pointwise meet of the access functions of the levels that set
/// the axis, which are those that name a path; the scratch bind alone is not naming one, so
/// a level with only it inherits. With none set the grant is the scratch paths such levels
/// bind, read-write, and the structural dirs. Otherwise each declared prefix of any level
/// is a candidate, kept at the min of every level's access there, where "none" under any
/// level drops it: disjoint grants leave nothing. Every lowered level that names a path also
/// holds the scratch bind, so the scratch dir survives the meet.
fn meet_fs(levels: &[LevelPolicy]) -> BTreeMap<PathBuf, FsMode> {
    let set: Vec<&[(PathBuf, FsMode)]> = levels.iter().filter_map(|l| l.fs.as_deref()).collect();
    if set.is_empty() {
        return levels
            .iter()
            .flat_map(|l| l.scratch.iter())
            .map(|path| (path.clone(), FsMode::ReadWrite))
            .collect();
    }

    // The union of every declared prefix across the levels that set fs.
    let candidates: BTreeSet<&PathBuf> = set
        .iter()
        .flat_map(|grant| grant.iter().map(|(path, _)| path))
        .collect();

    // Folded from ⊤; a level with no access drops the path entirely.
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

/// One level's access function at `path`: the mode of its longest declared prefix that is
/// an ancestor-or-equal of `path`, or `None` if none covers it.
fn level_access(grant: &[(PathBuf, FsMode)], path: &Path) -> Option<FsMode> {
    grant
        .iter()
        // Component-wise prefix semantics.
        .filter(|(prefix, _)| path.starts_with(prefix))
        // The longest prefix wins; paths in one level are distinct, so no tie.
        .max_by_key(|(prefix, _)| prefix.components().count())
        .map(|(_, mode)| *mode)
}

/// Binds each `@{run:KEY}` reference in a level's `paths` against the run's context map,
/// through [`afkd_lang::bind_run_context`], the one implementation every surface shares,
/// or leaves them literal with no map. Bound before the meet, so a run path meets a
/// concrete path that covers it, or that it covers, rather than both dropping out. The map
/// comes from the `RunContext`, so an `env` binding cannot move the boundary.
///
/// # Errors
///
/// A [`PolicyError`] at line `0` when a referenced key is absent: an unresolvable scratch
/// dir fails closed rather than binding a literal `@{run:…}` path.
fn bind_run_paths(
    paths: Vec<String>,
    context: Option<&BTreeMap<String, String>>,
) -> Result<Vec<String>, PolicyError> {
    let Some(context) = context else {
        return Ok(paths);
    };
    paths
        .into_iter()
        .map(|path| {
            afkd_lang::bind_run_context(&path, context)
                .map_err(|msg| PolicyError::new(format!("jail path: {msg}"), 0))
        })
        .collect()
}

/// Forces the granted dirs read-write in the composed grant, overriding the meet even
/// where it made them invisible, then forces the read-only carve-outs inside them, then
/// adds each read-only path as a read-only island, unless a read-only grant already reaches
/// it (its closest grant is read-only) or the grant names it exactly. The
/// carve-outs come after, and the grant sorts ancestor before descendant, so a backend
/// binding in order with later-bind-wins renders each one a read-only island in its
/// read-write parent: a confined agent cannot write what the daemon runs unconfined. Which
/// paths are carved is the worktree adapter's call.
fn force_structural_dirs(fs: &mut BTreeMap<PathBuf, FsMode>, dirs: &SpawnDirs) {
    for granted in &dirs.granted_dirs {
        fs.insert(granted.clone(), FsMode::ReadWrite);
    }
    // After the read-write dirs, so each carve-out wins for its exact path.
    for carveout in &dirs.read_only_carveouts {
        fs.insert(carveout.clone(), FsMode::ReadOnly);
    }
    // Judge every path against the grant before adding any, so their order changes nothing.
    let islands: Vec<&PathBuf> = dirs
        .read_only_paths
        .iter()
        .filter(|path| needs_read_only_bind(fs, path))
        .collect();
    for path in islands {
        fs.insert(path.clone(), FsMode::ReadOnly);
    }
}

/// Whether a read-only path needs a bind of its own in `fs`: when no entry covers it, or
/// its most specific covering entry (the longest prefix, as in [`level_access`]) is a
/// read-write ancestor, which makes it a read-only island. An exact entry keeps its mode,
/// and a path whose closest entry is read-only is already reached by it, where a bind of
/// its own could land on a link inside that entry's directory.
fn needs_read_only_bind(fs: &BTreeMap<PathBuf, FsMode>, path: &Path) -> bool {
    fs.iter()
        .filter(|(prefix, _)| path.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.components().count())
        .is_none_or(|(prefix, mode)| prefix.as_path() != path && matches!(mode, FsMode::ReadWrite))
}

/// Exhaustive composition tests on **synthetic multi-level stacks** (ADR-0011
/// §10): build 2–3 attachment levels and assert the composed [`ResolvedPolicy`].
/// The levels model the nesting depth `in_sandbox` scopes reach at runtime
/// (ADR-0015 §2). Trees are assembled directly — this crate parses no tokens.
#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a sandbox attachment from `(key, value, line)` entries; a `None` value is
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

    /// Builds a sandbox attachment from `(key, value, line)` entries.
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
        SettingsValue::List(items.iter().map(ToString::to_string).collect())
    }

    /// The network the written `lists` meet to.
    fn network_of(lists: &[&[&str]]) -> Network {
        Network::of(
            lists
                .iter()
                .map(|list| {
                    list.iter()
                        .map(|entry| parse_network_entry(entry).expect(entry))
                        .collect()
                })
                .collect(),
        )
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
            &'static [&'static [&'static str]],
            Vec<(&'static str, FsMode)>,
        );
        let none = || dirs(None, &[], &[], &[]);
        let work = || dirs(None, &["/work"], &[], &[]);
        let net = |entries: &[&str]| attach(vec![("network", list(entries), 1)]);
        let rw = |path: &str| attach(vec![("read_write", scalar(path), 1)]);
        let ro = |path: &str| attach(vec![("read_only", scalar(path), 1)]);
        let scratch = "/home/u/.local/state/afkd/runs/build/RUN_ID";
        let runs = "/var/lib/afkd/runs";
        let run_dir = "/var/lib/afkd/runs/build/RUN_ID";
        let in_runs = || dirs(None, &[], &[], &[("scratch_dir", run_dir)]);
        let literal = "/srv/déploiement/acme repo";
        // (label, levels outer to inner, the spawn's dirs, composed network, composed
        // fs in canonical order). The meet is commutative and the structural forcing
        // runs after it, so every row also composes the same with its levels reversed. No
        // row has a working dir, which `the_working_dir_is_bound_only_as_the_grant_reaches_it`
        // covers: `work` is a granted dir here, as a worktree's copy is.
        let cases: Vec<Case> = vec![
            (
                "one level is a no-op reduction that still forces a granted dir",
                vec![attach(vec![
                    ("network", list(&["*:443"]), 1),
                    ("read_write", scalar("/repo"), 2),
                ])],
                work(),
                &[&["*:443"]],
                vec![("/repo", Rw), ("/work", Rw)],
            ),
            // §4.1: the lists of the levels that set the axis, which a connection must all pass.
            (
                "a list meets an empty one",
                vec![net(&["*:443"]), net(&[])],
                none(),
                &[&[], &["*:443"]],
                vec![],
            ),
            (
                "a child cannot escalate past its parent",
                vec![net(&["localhost:*"]), net(&["*:443"])],
                none(),
                &[&["*:443"], &["localhost:*"]],
                vec![],
            ),
            (
                "a level silent on network inherits",
                vec![net(&["*:443"]), rw("/x")],
                none(),
                &[&["*:443"]],
                vec![("/x", Rw)],
            ),
            (
                "network unset everywhere reaches nothing",
                vec![rw("/a"), rw("/a")],
                none(),
                &[],
                vec![("/a", Rw)],
            ),
            // §4.2: the pointwise meet of the per-level access functions.
            (
                "both axes meet at once, so a child cannot upgrade ro",
                vec![
                    attach(vec![
                        ("network", list(&["*:443"]), 1),
                        ("read_write", scalar("/a"), 2),
                    ]),
                    attach(vec![
                        ("network", list(&["localhost:*"]), 1),
                        ("read_only", scalar("/a"), 2),
                    ]),
                ],
                none(),
                &[&["*:443"], &["localhost:*"]],
                vec![("/a", Ro)],
            ),
            (
                "narrowing to a subtree drops the parent",
                vec![rw("/a"), rw("/a/b")],
                none(),
                &[],
                vec![("/a/b", Rw)],
            ),
            (
                "a level silent on fs inherits",
                vec![rw("/a"), net(&[])],
                none(),
                &[&[]],
                vec![("/a", Rw)],
            ),
            (
                "disjoint grants meet to empty",
                vec![rw("/a"), rw("/b")],
                none(),
                &[],
                vec![],
            ),
            (
                "within a level the most specific prefix wins",
                vec![attach(vec![
                    ("read_write", scalar("/a"), 1),
                    ("read_only", scalar("/a/b"), 2),
                ])],
                none(),
                &[],
                vec![("/a", Rw), ("/a/b", Ro)],
            ),
            (
                "across levels the most specific prefix clamps the subtree",
                vec![rw("/a"), ro("/a/b")],
                none(),
                &[],
                vec![("/a/b", Ro)],
            ),
            (
                "three levels compose pointwise",
                vec![rw("/a"), rw("/a"), ro("/a/b")],
                none(),
                &[],
                vec![("/a/b", Ro)],
            ),
            (
                "a list of paths",
                vec![attach(vec![
                    ("read_write", list(&["/a", "/b"]), 1),
                    ("read_only", scalar("/c"), 2),
                ])],
                none(),
                &[],
                vec![("/a", Rw), ("/b", Rw), ("/c", Ro)],
            ),
            // The fs grants are declaration lists, so a repeated line adds to them.
            (
                "a repeated read_write adds every grant",
                vec![attach(vec![
                    ("read_only", scalar("/usr/lib/afkd/skills"), 2),
                    ("network", list(&[]), 3),
                    ("read_write", scalar("/srv/afkd/runs"), 4),
                    ("read_write", scalar("/home/dev/Ünïcødé 空間/📦"), 5),
                ])],
                none(),
                &[&[]],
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
                &[],
                vec![("/srv/déploiement", Rw)],
            ),
            // §4.3: the granted dirs are forced read-write after the meet, never
            // narrowable, whatever the meet made of them.
            (
                "only network set leaves just the granted dirs",
                vec![net(&["*:443"]), net(&["*:443"])],
                work(),
                &[&["*:443"]],
                vec![("/work", Rw)],
            ),
            (
                "the granted dirs union is forced read-write",
                vec![net(&[])],
                dirs(None, &["/work", "/scratch", "/store"], &[], &[]),
                &[&[]],
                vec![("/scratch", Rw), ("/store", Rw), ("/work", Rw)],
            ),
            (
                "a granted dir the meet made none",
                vec![rw("/a"), rw("/b")],
                work(),
                &[],
                vec![("/work", Rw)],
            ),
            (
                "a granted dir the meet made read-only",
                vec![ro("/work"), ro("/work")],
                work(),
                &[],
                vec![("/work", Rw)],
            ),
            // ADR-0015 §6: read-only islands inside the read-write store, after their
            // parent in canonical order so a later-bind-wins backend renders them so.
            (
                "carve-outs are read-only inside their read-write parent",
                vec![net(&[])],
                dirs(None, &["/store"], &["/store/locked", "/store/sealed"], &[]),
                &[&[]],
                vec![("/store", Rw), ("/store/locked", Ro), ("/store/sealed", Ro)],
            ),
            (
                "a policy naming a carve-out read-write cannot widen it",
                vec![attach(vec![("read_write", list(&["/store/locked"]), 1)])],
                dirs(None, &["/store"], &["/store/locked"], &[]),
                &[],
                vec![("/store", Rw), ("/store/locked", Ro)],
            ),
            // §9.8: the program serving an agent's tools, bound read-only where no grant
            // reaches it: an island under a read-write dir, beside a policy's read-only root,
            // left to a read-only grant that reaches it, and its own mode kept where a grant
            // names it exactly.
            (
                "a read-only path is an island under a read-write dir",
                vec![net(&[])],
                dirs(None, &["/work", "/tmp/afkd-tools-x"], &[], &[])
                    .with_read_only_paths(vec![PathBuf::from("/work/bin/afkd")]),
                &[&[]],
                vec![
                    ("/tmp/afkd-tools-x", Rw),
                    ("/work", Rw),
                    ("/work/bin/afkd", Ro),
                ],
            ),
            (
                "a read-only path the policy does not reach is added",
                vec![ro("/usr")],
                work()
                    .with_read_only_paths(vec![PathBuf::from("/home/u/.local/bin/デプロイ afkd")]),
                &[],
                vec![
                    ("/home/u/.local/bin/デプロイ afkd", Ro),
                    ("/usr", Ro),
                    ("/work", Rw),
                ],
            ),
            (
                "a read-only path a read-only grant reaches is left to it",
                vec![ro("/usr")],
                work().with_read_only_paths(vec![
                    PathBuf::from("/usr/lib/libcap.so.2"),
                    PathBuf::from("/usr/lib/libcap.so.2.78"),
                    PathBuf::from("/opt/afkd/afkd"),
                ]),
                &[],
                vec![("/opt/afkd/afkd", Ro), ("/usr", Ro), ("/work", Rw)],
            ),
            (
                "a read-only path under a carve-out in a read-write store is left to it",
                vec![net(&[])],
                dirs(None, &["/store"], &["/store/locked"], &[])
                    .with_read_only_paths(vec![PathBuf::from("/store/locked/bin/afkd")]),
                &[&[]],
                vec![("/store", Rw), ("/store/locked", Ro)],
            ),
            (
                "a read-only path a grant names exactly keeps the grant's mode",
                vec![rw("/opt/afkd")],
                dirs(None, &["/work"], &[], &[])
                    .with_read_only_paths(vec![PathBuf::from("/opt/afkd"), PathBuf::from("/work")]),
                &[],
                vec![("/opt/afkd", Rw), ("/work", Rw)],
            ),
            // §4.3: a deferred `@{run:KEY}` path binds against the run context per level,
            // before the meet.
            (
                "a deferred scratch ref resolves to the run's dir",
                vec![rw("@{run:scratch_dir}")],
                dirs(None, &[], &[], &[("scratch_dir", scratch)]),
                &[],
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
                &[],
                vec![
                    ("/runs/svc/RUN_ID/RUN_ID", Rw),
                    ("/runs/svc/RUN_ID/cache", Ro),
                ],
            ),
            (
                "a plain path is untouched under a context",
                vec![rw("/repo")],
                dirs(None, &[], &[], &[("scratch_dir", "/runs/svc/RUN_ID")]),
                &[],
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
                &[],
                vec![
                    ("/etc/ssl", Ro),
                    (scratch, Rw),
                    ("/nix/store", Ro),
                    (literal, Rw),
                    ("/usr", Ro),
                    ("/var/tmp/acme", Rw),
                ],
            ),
            (
                "a run path under a concrete parent grant keeps its mode",
                vec![
                    rw(runs),
                    attach(vec![
                        ("read_only", scalar("/usr"), 1),
                        ("read_write", scalar("@{run:scratch_dir}"), 2),
                    ]),
                ],
                in_runs(),
                &[],
                vec![(run_dir, Rw)],
            ),
            (
                "a run path meets the same dir named by its value",
                vec![
                    attach(vec![
                        ("read_only", scalar("/usr"), 1),
                        ("read_write", scalar("@{run:scratch_dir}"), 2),
                    ]),
                    rw(run_dir),
                ],
                in_runs(),
                &[],
                vec![(run_dir, Rw)],
            ),
            (
                "a run path read-only under its parent's read-write clamps it",
                vec![rw(runs), ro("@{run:scratch_dir}/cache")],
                in_runs(),
                &[],
                vec![("/var/lib/afkd/runs/build/RUN_ID/cache", Ro)],
            ),
            (
                "a run path and its value in one level resolve read-write",
                vec![attach(vec![
                    ("read_only", scalar("@{run:scratch_dir}"), 1),
                    ("read_write", scalar(run_dir), 2),
                ])],
                in_runs(),
                &[],
                vec![(run_dir, Rw)],
            ),
            // Lowering binds the scratch dir into every sandbox; that bind alone is not a
            // level naming a path, so the level inherits the paths of the one it is in.
            (
                "a level naming only the scratch dir inherits the outer's paths",
                vec![
                    attach(vec![
                        ("read_only", scalar("/usr"), 1),
                        ("read_write", scalar("/repo"), 2),
                        ("read_write", scalar("@{run:scratch_dir}"), 3),
                    ]),
                    attach(vec![
                        ("network", list(&[]), 1),
                        ("read_write", scalar("@{run:scratch_dir}"), 2),
                    ]),
                ],
                dirs(None, &[], &[], &[("scratch_dir", scratch)]),
                &[&[]],
                vec![(scratch, Rw), ("/repo", Rw), ("/usr", Ro)],
            ),
            (
                "every level naming only the scratch dir grants just that dir",
                vec![
                    attach(vec![
                        ("network", list(&["*:443"]), 1),
                        ("read_write", scalar("@{run:scratch_dir}"), 2),
                    ]),
                    attach(vec![
                        ("network", list(&[]), 1),
                        ("read_write", scalar("@{run:scratch_dir}"), 2),
                    ]),
                ],
                dirs(None, &[], &[], &[("scratch_dir", scratch)]),
                &[&[], &["*:443"]],
                vec![(scratch, Rw)],
            ),
            (
                "a level naming its own path beside the scratch dir is still met",
                vec![
                    attach(vec![
                        ("read_only", scalar("/usr"), 1),
                        ("read_write", scalar("/repo"), 2),
                        ("read_write", scalar("@{run:scratch_dir}"), 3),
                    ]),
                    attach(vec![
                        ("read_write", scalar("/repo/target"), 1),
                        ("read_write", scalar("@{run:scratch_dir}"), 2),
                    ]),
                ],
                dirs(None, &[], &[], &[("scratch_dir", scratch)]),
                &[],
                vec![(scratch, Rw), ("/repo/target", Rw)],
            ),
        ];
        for (label, levels, dirs, network, fs) in cases {
            let expected = ResolvedPolicy {
                network: network_of(network),
                fs: fs.into_iter().map(|(p, m)| (PathBuf::from(p), m)).collect(),
                hidden_working_dir: None,
                env: Vec::new(),
                memory: None,
                swap: None,
            };
            let reversed: Vec<_> = levels.iter().rev().cloned().collect();
            for stack in [levels, reversed] {
                let composed = compose(&SandboxStack(stack), &dirs).expect(label);
                assert_eq!(composed.as_ref(), Some(&expected), "{label}");
            }
        }
    }

    #[test]
    fn the_working_dir_is_bound_only_as_the_grant_reaches_it() {
        use FsMode::{ReadOnly as Ro, ReadWrite as Rw};
        type Case = (
            &'static str,
            Vec<SandboxPolicy>,
            SpawnDirs,
            Vec<(&'static str, FsMode)>,
            Option<&'static str>,
        );
        let net = |entries: &[&str]| attach(vec![("network", list(entries), 1)]);
        let rw = |path: &str| attach(vec![("read_write", scalar(path), 1)]);
        let ro = |path: &str| attach(vec![("read_only", scalar(path), 1)]);
        let work = || dirs(Some("/work"), &[], &[], &[]);
        // (label, levels outer to inner, the spawn's dirs, composed fs in canonical order,
        // the hidden working dir). Every row also composes the same with its levels reversed.
        let cases: Vec<Case> = vec![
            ("no grant", vec![net(&[])], work(), vec![], Some("/work")),
            (
                "a grant below it",
                vec![ro("/work/cache")],
                work(),
                vec![("/work/cache", Ro)],
                Some("/work"),
            ),
            (
                "a read-only grant of it",
                vec![ro("/work")],
                work(),
                vec![("/work", Ro)],
                None,
            ),
            (
                "a read-write grant of an ancestor",
                vec![rw("/srv")],
                dirs(Some("/srv/app"), &[], &[], &[]),
                vec![("/srv", Rw)],
                None,
            ),
            (
                "a read-write grant of it",
                vec![rw("/work")],
                work(),
                vec![("/work", Rw)],
                None,
            ),
            (
                "disjoint grants",
                vec![rw("/a"), rw("/b")],
                work(),
                vec![],
                Some("/work"),
            ),
            // A worktree's copy: a granted dir with read-only carve-outs, whatever the policy.
            (
                "a granted dir with carve-outs",
                vec![net(&[])],
                dirs(Some("/work"), &["/work"], &["/work/.git/hooks"], &[]),
                vec![("/work", Rw), ("/work/.git/hooks", Ro)],
                None,
            ),
            (
                "a read-only path under it",
                vec![net(&[])],
                work().with_read_only_paths(vec![PathBuf::from("/work/bin/afkd")]),
                vec![("/work/bin/afkd", Ro)],
                Some("/work"),
            ),
            (
                "no working dir",
                vec![net(&[])],
                SpawnDirs::default(),
                vec![],
                None,
            ),
        ];
        for (label, levels, dirs, fs, hidden) in cases {
            let reversed: Vec<_> = levels.iter().rev().cloned().collect();
            for stack in [levels, reversed] {
                let composed = compose(&SandboxStack(stack), &dirs)
                    .expect(label)
                    .expect("a stack of levels is confined");
                let granted: Vec<_> = composed
                    .fs
                    .iter()
                    .map(|(path, mode)| (path.to_str().expect("a utf-8 path"), *mode))
                    .collect();
                assert_eq!(granted, fs, "{label}");
                assert_eq!(
                    composed.hidden_working_dir,
                    hidden.map(PathBuf::from),
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn a_connection_passes_only_when_every_list_names_it() {
        type Reached<'a> = &'a [(&'a str, u16)];
        let to = |host: &str, port: u16| (Destination::of(host), port);
        // (label, the lists, what passes, what does not).
        let cases: [(&str, &[&[&str]], Reached<'_>, Reached<'_>); 5] = [
            (
                "no list reaches nothing",
                &[],
                &[],
                &[("github.com", 443), ("localhost", 1)],
            ),
            (
                "an empty list reaches nothing, whatever the other lists name",
                &[&[], &["*:443", "localhost:*"]],
                &[],
                &[("github.com", 443), ("127.0.0.1", 8080)],
            ),
            (
                "one list reaches what it names",
                &[&["github.com:22", "*.crates.io:443", "localhost:5432"]],
                &[("github.com", 22), ("index.crates.io", 443), ("::1", 5432)],
                &[("github.com", 443), ("crates.io", 443), ("localhost", 5433)],
            ),
            (
                "nested lists reach only what both name",
                &[
                    &["*:443", "localhost:*"],
                    &["api.anthropic.com:443", "localhost:5432"],
                ],
                &[("api.anthropic.com", 443), ("localhost", 5432)],
                &[("github.com", 443), ("localhost", 8080)],
            ),
            (
                "a wider inner list cannot widen the outer one",
                &[&["github.com:443"], &["*:443", "localhost:*"]],
                &[("github.com", 443)],
                &[("example.org", 443), ("localhost", 80)],
            ),
        ];
        for (label, lists, passes, refused) in cases {
            let network = network_of(lists);
            for &(host, port) in passes {
                let (destination, port) = to(host, port);
                assert!(network.allows(&destination, port), "{label}: {host}:{port}");
            }
            for &(host, port) in refused {
                let (destination, port) = to(host, port);
                assert!(
                    !network.allows(&destination, port),
                    "{label}: {host}:{port}"
                );
            }
            assert_eq!(
                network.reaches_nothing(),
                passes.is_empty(),
                "{label}: reaches nothing"
            );
        }
    }

    #[test]
    fn a_network_reads_back_from_its_arguments() {
        for lists in [
            &[][..],
            &[&[][..]],
            &[
                &["github.com:443", "[2001:db8::1]:443"][..],
                &["localhost:*", "*.crates.io:443"],
            ],
        ] {
            let network = network_of(lists);
            assert_eq!(Network::from_args(&network.to_args()), Ok(network.clone()));
            assert_eq!(
                Network::from_env_value(&network.to_env_value()),
                Ok(network.clone())
            );
        }
        let args = |args: &[&str]| args.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            Network::from_args(&args(&["github.com:443"])),
            Err("network entry `github.com:443` comes before any --list".to_owned())
        );
        assert_eq!(
            Network::from_args(&args(&["--list", "github.com"])),
            Err(
                "network entry `github.com`: the entry has no port; add one, as \"github.com:443\""
                    .to_owned()
            )
        );
    }

    #[test]
    fn network_limit_meets_as_compose_and_names_the_refusing_level() {
        let net = |entries: &[&str]| attach(vec![("network", list(entries), 1)]);
        let rw = || attach(vec![("read_write", scalar("/srv/déploiement"), 1)]);
        let api = (Destination::of("api.example.com"), 443);
        // (label, levels outer to inner, the level that refuses api.example.com:443).
        let cases = [
            ("an empty list refuses", vec![net(&[])], Some(0)),
            (
                "a list naming it lets it through",
                vec![net(&["*:443"])],
                None,
            ),
            (
                "an inner empty list tightens an outer one",
                vec![net(&["*:443"]), net(&[])],
                Some(1),
            ),
            (
                "an inner wide list cannot widen an outer empty one",
                vec![net(&[]), net(&["*:443"])],
                Some(0),
            ),
            (
                "an inner level silent on network inherits the outer list",
                vec![net(&["api.example.com:443"]), rw()],
                None,
            ),
            (
                "the innermost list that refuses is named",
                vec![
                    net(&["localhost:*"]),
                    net(&["*:443"]),
                    net(&["localhost:*"]),
                ],
                Some(2),
            ),
            (
                "no level sets network, so the innermost refuses",
                vec![rw(), rw()],
                Some(1),
            ),
        ];
        for (label, levels, refusing) in cases {
            let stack = SandboxStack(levels);
            let limit = network_limit(&stack).expect(label).expect(label);
            assert_eq!(limit.refusal(&api.0, api.1), refusing, "{label}");
            let composed = compose(&stack, &SpawnDirs::default())
                .expect(label)
                .expect(label);
            assert_eq!(
                composed.network.allows(&api.0, api.1),
                refusing.is_none(),
                "{label}: one law with compose"
            );
        }
        assert_eq!(network_limit(&SandboxStack::default()), Ok(None));
        let bad = SandboxStack(vec![net(&["*:443"]), net(&["vpn"])]);
        assert_eq!(network_limit(&bad), validate(&bad).map(|()| None));
    }

    #[test]
    fn ceilings_meet_by_minimum() {
        // (label, three levels outer to inner, composed memory, composed swap).
        type Case = (&'static str, [SandboxPolicy; 3], Option<u64>, Option<u64>);
        const M: u64 = 1 << 20;
        const G: u64 = 1 << 30;
        let sized = |memory: Option<&str>, swap: Option<&str>| {
            let mut entries = vec![("network", list(&["localhost:*"]), 1)];
            entries.extend(memory.map(|m| ("memory", scalar(m), 2)));
            entries.extend(swap.map(|s| ("swap", scalar(s), 3)));
            attach(entries)
        };
        let cases: Vec<Case> = vec![
            (
                "no level sets a ceiling",
                [sized(None, None), sized(None, None), sized(None, None)],
                None,
                None,
            ),
            (
                "an inner level lowers the outer one",
                [
                    sized(Some("8G"), Some("1G")),
                    sized(None, None),
                    sized(Some("512M"), Some("0")),
                ],
                Some(512 * M),
                Some(0),
            ),
            (
                "an inner level cannot raise it",
                [
                    sized(Some("2G"), None),
                    sized(Some("8G"), Some("4G")),
                    sized(None, Some("1G")),
                ],
                Some(2 * G),
                Some(G),
            ),
            (
                "a level silent on one ceiling leaves the other's meet alone",
                [
                    sized(None, Some("256M")),
                    sized(Some("64M"), None),
                    sized(Some("300"), None),
                ],
                Some(300),
                Some(256 * M),
            ),
        ];
        let dirs = dirs(Some("/work"), &[], &[], &[]);
        for (label, levels, memory, swap) in cases {
            let expected = ResolvedPolicy {
                network: network_of(&[&["localhost:*"]]),
                fs: Vec::new(),
                hidden_working_dir: Some(PathBuf::from("/work")),
                env: Vec::new(),
                memory,
                swap,
            };
            // The meet is commutative: every order of the three composes alike.
            for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2], [2, 0, 1]] {
                let stack = SandboxStack(order.iter().map(|&i| levels[i].clone()).collect());
                let composed = compose(&stack, &dirs).expect(label);
                assert_eq!(composed.as_ref(), Some(&expected), "{label} {order:?}");
            }
        }
    }

    #[test]
    fn env_meets_as_the_lists_the_levels_set() {
        let env = |names: &[&str]| {
            attach(vec![
                ("network", list(&["api.anthropic.com:443"]), 1),
                ("env", list(names), 2),
            ])
        };
        let silent = || attach(vec![("read_write", scalar("/srv/déploiement/リポ"), 1)]);
        // (label, levels outer to inner, the names passed on). The meet is commutative, so
        // every row also composes the same with its levels reversed.
        let cases: Vec<(&str, Vec<SandboxPolicy>, &[&str])> = vec![
            ("no level sets env passes nothing", vec![silent()], &[]),
            (
                "no level of two sets env passes nothing",
                vec![silent(), attach(vec![("network", list(&[]), 1)])],
                &[],
            ),
            (
                "one level passes what it lists, a repeat folded",
                vec![env(&[
                    "PATH",
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "LC_ALL",
                    "_PRIVATE",
                    "http_proxy",
                    "PATH",
                ])],
                &[
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "LC_ALL",
                    "PATH",
                    "_PRIVATE",
                    "http_proxy",
                ],
            ),
            (
                "a lone name is a list of one",
                vec![attach(vec![
                    ("network", list(&[]), 1),
                    ("env", scalar("PATH"), 2),
                ])],
                &["PATH"],
            ),
            (
                "an empty list passes nothing whatever another lists",
                vec![env(&["HOME", "PATH"]), env(&[])],
                &[],
            ),
            (
                "a level silent on env inherits",
                vec![env(&["HOME", "PATH"]), silent()],
                &["HOME", "PATH"],
            ),
            (
                "a name only the inner of two lists is not passed",
                vec![env(&["PATH"]), env(&["PATH", "CLAUDE_CODE_OAUTH_TOKEN"])],
                &["PATH"],
            ),
            (
                "both list: only the names both list",
                vec![
                    env(&["HOME", "PATH", "GH_TOKEN"]),
                    env(&["PATH", "INNER_ONLY"]),
                ],
                &["PATH"],
            ),
            (
                "three levels pass what all three list",
                vec![
                    env(&["HOME", "LANG", "PATH", "CLAUDE_CODE_OAUTH_TOKEN"]),
                    silent(),
                    env(&["LANG", "PATH", "CLAUDE_CODE_OAUTH_TOKEN"]),
                    env(&["PATH", "CLAUDE_CODE_OAUTH_TOKEN", "OPENAI_API_KEY"]),
                ],
                &["CLAUDE_CODE_OAUTH_TOKEN", "PATH"],
            ),
        ];
        for (label, levels, passed) in cases {
            let reversed: Vec<_> = levels.iter().rev().cloned().collect();
            for stack in [levels, reversed] {
                let composed = compose(&SandboxStack(stack), &SpawnDirs::default())
                    .expect(label)
                    .expect(label);
                assert_eq!(composed.env, passed, "{label}");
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
                "invalid jail policy: jail path: run-context key `scratch_dir` has no \
                 value for this run",
                0,
                false,
            ),
            (
                "a path key no occurrence of which carries a value",
                level(&[("read_write", None, 2), ("read_write", None, 3)]),
                SpawnDirs::default(),
                "invalid jail policy (line 2): setting `read_write` expects one or more \
                 path values",
                2,
                true,
            ),
            (
                "an unknown key, with a hint",
                attach(vec![("netwrok", scalar("off"), 7)]),
                SpawnDirs::default(),
                "invalid jail policy (line 7): unknown setting `netwrok`; did you mean \
                 `network`?",
                7,
                true,
            ),
            // `network` is one list, so a second line could only have meant a
            // replacement that find-first would leave unapplied in silence.
            (
                "a repeated network",
                attach(vec![
                    ("read_only", scalar("/usr/lib/afkd/skills"), 2),
                    ("network", list(&[]), 3),
                    ("read_write", scalar("@{run:scratch_dir}"), 4),
                    ("network", list(&["*:443"]), 6),
                ]),
                SpawnDirs::default(),
                "invalid jail policy (line 6): setting `network` is set more than once \
                 (line 3 already set it); keep one",
                6,
                true,
            ),
            (
                "a network entry with no port",
                attach(vec![(
                    "network",
                    list(&["api.anthropic.com:443", "github.com"]),
                    4,
                )]),
                SpawnDirs::default(),
                "invalid jail policy (line 4): network entry `github.com`: the entry has no \
                 port; add one, as \"github.com:443\"",
                4,
                true,
            ),
            // A lone `host` is a name like any other: an entry with no port.
            (
                "a network host",
                attach(vec![("network", scalar("host"), 5)]),
                SpawnDirs::default(),
                "invalid jail policy (line 5): network entry `host`: the entry has no port; \
                 add one, as \"host:443\"",
                5,
                true,
            ),
            (
                "a memory that is not a size",
                attach(vec![
                    ("network", list(&[]), 1),
                    ("memory", scalar("8 GB"), 2),
                ]),
                SpawnDirs::default(),
                "invalid jail policy (line 2): setting `memory` expects a size such as \
                 `8G`, not `8 GB`",
                2,
                true,
            ),
            (
                "a repeated swap",
                attach(vec![("swap", scalar("1G"), 3), ("swap", scalar("2G"), 4)]),
                SpawnDirs::default(),
                "invalid jail policy (line 4): setting `swap` is set more than once \
                 (line 3 already set it); keep one",
                4,
                true,
            ),
            (
                "an env entry that is not a name",
                attach(vec![
                    ("network", list(&[]), 1),
                    ("env", list(&["HOME", "GH-TOKEN", "$PATH"]), 3),
                ]),
                SpawnDirs::default(),
                "invalid jail policy (line 3): env entry `GH-TOKEN` is not an environment \
                 variable name",
                3,
                true,
            ),
            // `env` is one list, so a second line could only have meant a replacement, as
            // for `network`.
            (
                "a repeated env",
                attach(vec![
                    ("env", list(&["HOME", "PATH"]), 2),
                    ("network", list(&[]), 3),
                    ("env", list(&["PATH"]), 4),
                ]),
                SpawnDirs::default(),
                "invalid jail policy (line 4): setting `env` is set more than once \
                 (line 2 already set it); keep one",
                4,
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
                    ("network", list(&[]), 1),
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
                    attach(vec![("network", list(&[]), 1)]),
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
                    ("network", list(&[]), 1),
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

    /// The scratch dir the narrowing tests' runs bind.
    const SCRATCH: &str = "/var/lib/afkd/runs/build/RUN_ID";

    /// The context a scope's `@{run:scratch_dir}` binds against.
    fn scratch_context() -> BTreeMap<String, String> {
        BTreeMap::from([("scratch_dir".to_owned(), SCRATCH.to_owned())])
    }

    /// A record that sets every axis, as a lowered `sandbox` does: a network list, an env
    /// list, read-only `/usr`, and the work tree and the scratch bind read-write.
    fn setting_every_axis() -> SandboxStack {
        SandboxStack(vec![attach(vec![
            ("network", list(&["github.com:443"]), 1),
            ("env", list(&["PATH"]), 2),
            ("read_only", scalar("/usr"), 3),
            ("read_write", list(&["/work", "@{run:scratch_dir}"]), 4),
        ])
        .named("strict")])
    }

    /// A record that sets no axis but the scratch bind every lowered sandbox holds.
    fn setting_no_axis() -> SandboxStack {
        SandboxStack(vec![attach(vec![
            ("memory", scalar("8G"), 1),
            ("read_write", scalar("@{run:scratch_dir}"), 2),
        ])
        .named("loose")])
    }

    /// A level a body pushes to widen every axis.
    fn widening() -> SandboxPolicy {
        attach(vec![
            ("network", list(&["*:443"]), 1),
            ("env", list(&["HOME"]), 2),
            ("read_write", scalar("/"), 3),
        ])
    }

    /// `stack` composed for a spawn in `/work` of a run whose scratch dir is [`SCRATCH`].
    fn composed(stack: &SandboxStack) -> ResolvedPolicy {
        let dirs = dirs(Some("/work"), &[], &[], &[("scratch_dir", SCRATCH)]);
        compose(stack, &dirs)
            .expect("composes")
            .expect("a stack of levels is confined")
    }

    /// `record`'s levels then `pushed`, as a body that pushed them sends its stack.
    fn sent_after(record: &SandboxStack, pushed: Vec<SandboxPolicy>) -> SandboxStack {
        let mut levels = record.0.clone();
        levels.extend(pushed);
        SandboxStack(levels)
    }

    #[test]
    fn a_pushed_level_widens_nothing_the_record_grants() {
        for record in [setting_every_axis(), setting_no_axis()] {
            let sent = sent_after(&record, vec![widening()]);
            let stack = narrowed(&record, &sent, &scratch_context()).expect("narrows");
            let without = composed(&sent);
            let alone = composed(&record);
            let result = composed(&stack);

            assert!(
                result
                    .fs
                    .iter()
                    .all(|(path, mode)| alone.fs.iter().any(|(p, m)| p == path && mode <= m)),
                "no wider fs than {:?}: {:?}",
                alone.fs,
                result.fs
            );
            assert!(
                result.env.iter().all(|name| alone.env.contains(name)),
                "no wider env than {:?}: {:?}",
                alone.env,
                result.env
            );
            for host in ["evil.example", "github.com"] {
                let destination = Destination::of(host);
                assert!(
                    !result.network.allows(&destination, 443)
                        || alone.network.allows(&destination, 443),
                    "{host} is reached only where the record reaches it"
                );
            }
            if alone.network.reaches_nothing() {
                // Without the ceiling the pushed level would have granted all three.
                assert!(without.fs.iter().any(|(path, _)| path == Path::new("/")));
                assert_eq!(without.env, ["HOME"]);
                assert!(without
                    .network
                    .allows(&Destination::of("evil.example"), 443));
                assert!(result.network.reaches_nothing());
                assert_eq!(result.fs, alone.fs);
            }
        }
    }

    #[test]
    fn a_record_that_sets_every_axis_meets_a_pushed_level_on_each() {
        let record = setting_every_axis();
        let sent = sent_after(&record, vec![widening()]);
        let result = composed(&narrowed(&record, &sent, &scratch_context()).expect("narrows"));
        assert_eq!(result.env, Vec::<String>::new(), "PATH meets HOME");
        assert!(result.network.allows(&Destination::of("github.com"), 443));
        assert!(!result.network.allows(&Destination::of("evil.example"), 443));
        let paths: Vec<&Path> = result.fs.iter().map(|(path, _)| path.as_path()).collect();
        // `/usr` stays read-only: the pushed `/` is read-write, and the meet takes the lower.
        assert_eq!(
            paths,
            [Path::new("/usr"), Path::new(SCRATCH), Path::new("/work")]
        );
        assert_eq!(result.fs[0].1, FsMode::ReadOnly);
    }

    #[test]
    fn a_sent_stack_equal_to_the_record_is_the_record() {
        for record in [setting_every_axis(), setting_no_axis()] {
            assert_eq!(
                narrowed(&record, &record.clone(), &scratch_context()),
                Ok(record)
            );
        }
    }

    #[test]
    fn an_empty_record_returns_the_pushed_levels_and_no_pushed_level_the_record() {
        let sent = SandboxStack(vec![widening()]);
        assert_eq!(
            narrowed(&SandboxStack::default(), &sent, &BTreeMap::new()),
            Ok(sent)
        );
        let record = setting_every_axis();
        assert_eq!(
            narrowed(&record, &SandboxStack::default(), &scratch_context()),
            Ok(record)
        );
    }

    #[test]
    fn a_rewritten_prefix_is_all_pushed() {
        let record = setting_every_axis();
        // The body sends its own levels where the record's should be.
        let rewritten = SandboxStack(vec![widening(), widening()]);
        let result = narrowed(&record, &rewritten, &scratch_context()).expect("narrows");
        assert_eq!(result.0.len(), record.0.len() + 2 + 1);
        assert_eq!(result.0[0], record.0[0], "the record's own level leads");
        assert_eq!(result.0[1..3], rewritten.0[..]);
        let ceiling = result.0.last().expect("a ceiling");
        assert_eq!(
            ceiling.name(),
            Some("strict"),
            "named for the innermost level"
        );
        assert_eq!(composed(&result).env, Vec::<String>::new());
    }

    #[test]
    fn the_ceiling_never_changes_what_the_record_alone_composes_to() {
        // A level that grants no more than the scratch dir the record binds.
        let harmless = || attach(vec![("read_write", scalar("@{run:scratch_dir}"), 1)]);
        for record in [setting_every_axis(), setting_no_axis()] {
            let sent = sent_after(&record, vec![harmless()]);
            let result = narrowed(&record, &sent, &scratch_context()).expect("narrows");
            let (result, alone) = (composed(&result), composed(&record));
            // A record that sets no network composes to no list; the ceiling's empty list
            // reaches nothing too, which is the same grant.
            assert_eq!(
                result.network.reaches_nothing(),
                alone.network.reaches_nothing()
            );
            if !alone.network.reaches_nothing() {
                assert_eq!(result.network, alone.network);
            }
            assert_eq!(result.fs, alone.fs);
            assert_eq!(result.env, alone.env);
            assert_eq!((result.memory, result.swap), (alone.memory, alone.swap));
        }
    }

    #[test]
    fn a_record_with_no_path_and_no_scratch_bind_has_nothing_to_narrow_within() {
        let record = SandboxStack(vec![attach(vec![("network", list(&["a.example:1"]), 1)])]);
        let sent = sent_after(&record, vec![widening()]);
        let err = narrowed(&record, &sent, &scratch_context()).expect_err("no scratch path");
        assert!(err.message().contains("scratch"), "{err}");
        // Unbound, a record's scratch path fails closed as it does at a spawn.
        let record = setting_no_axis();
        let sent = sent_after(&record, vec![widening()]);
        assert!(narrowed(&record, &sent, &BTreeMap::new()).is_err());
    }

    /// A policy over `fs`, `network` and `env`, with no ceilings.
    fn granting(fs: &[(&str, FsMode)], network: &[&[&str]], env: &[&str]) -> ResolvedPolicy {
        ResolvedPolicy {
            network: network_of(network),
            fs: fs
                .iter()
                .map(|(path, mode)| (PathBuf::from(path), *mode))
                .collect(),
            hidden_working_dir: None,
            env: env.iter().map(ToString::to_string).collect(),
            memory: None,
            swap: None,
        }
    }

    #[test]
    fn a_policy_with_the_jails_grants_and_more_grants_all_of_it() {
        let jail = granting(
            &[("/usr/", FsMode::ReadOnly), ("/work/", FsMode::ReadWrite)],
            &[&["a.example:443"]],
            &["HOME"],
        );
        assert!(jail.grants_all_of(&jail));
        // The structural dirs a spawn adds, a wider mode and a ceiling change nothing.
        let mut spawn = granting(
            &[
                ("/tmp/日本/", FsMode::ReadWrite),
                ("/usr/", FsMode::ReadWrite),
                ("/work/", FsMode::ReadWrite),
            ],
            &[&["a.example:443"]],
            &["HOME", "PATH"],
        );
        spawn.memory = Some(1 << 30);
        assert!(spawn.grants_all_of(&jail));
    }

    #[test]
    fn a_policy_narrower_than_the_jail_on_any_axis_does_not_grant_all_of_it() {
        let jail = granting(
            &[("/usr/", FsMode::ReadOnly), ("/work/", FsMode::ReadWrite)],
            &[&["a.example:443"]],
            &["HOME"],
        );
        let narrower = [
            granting(
                &[("/usr/", FsMode::ReadOnly)],
                &[&["a.example:443"]],
                &["HOME"],
            ),
            granting(
                &[("/usr/", FsMode::ReadOnly), ("/work/", FsMode::ReadOnly)],
                &[&["a.example:443"]],
                &["HOME"],
            ),
            granting(
                &[("/usr/", FsMode::ReadOnly), ("/work/", FsMode::ReadWrite)],
                &[&["a.example:443"], &["b.example:443"]],
                &["HOME"],
            ),
            granting(
                &[("/usr/", FsMode::ReadOnly), ("/work/", FsMode::ReadWrite)],
                &[],
                &["HOME"],
            ),
            granting(
                &[("/usr/", FsMode::ReadOnly), ("/work/", FsMode::ReadWrite)],
                &[&["a.example:443"]],
                &[],
            ),
            // A path under one of the jail's is not the jail's path.
            granting(
                &[
                    ("/usr/bin/", FsMode::ReadOnly),
                    ("/work/", FsMode::ReadWrite),
                ],
                &[&["a.example:443"]],
                &["HOME"],
            ),
        ];
        for spawn in narrower {
            assert!(!spawn.grants_all_of(&jail), "{spawn:?}");
        }
    }
}
