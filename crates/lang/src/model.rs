//! Plain value types describing a loaded configuration. An agent's worker-specific
//! settings stay in an uninterpreted [`SettingsTree`] each provider reads itself; the
//! model holds no logic, does no I/O and names no vendor.

use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use afkd_lang_derive::StripSpans;
use serde::{Deserialize, Serialize};

use crate::schema::Secrets;
use crate::settings::SettingsTree;

/// A fully loaded and validated configuration, its definitions in source order.
#[derive(Debug, Clone, Default, PartialEq, Eq, StripSpans)]
pub struct Config {
    /// The procs, as workflows.
    pub workflows: Vec<Workflow>,
    /// A script's `main` (reference §18.2), shaped as a run slot so a run passes it the run
    /// and the arguments as a trigger's payload; `None` for a daemon config.
    pub main: Option<Arc<crate::ir::Code>>,
    /// Services the run mode supervises, one trigger each.
    pub services: Vec<Service>,
    /// Named agents, which sends name.
    pub agents: Vec<Agent>,
    /// Named confinement policies, each an uninterpreted [`SettingsTree`].
    pub sandboxes: Vec<Sandbox>,
    /// Named cross-service mutual-exclusion lanes. A declaration exists so an undefined
    /// reference faults at load and the name resolves through namespaces.
    pub queues: Vec<Queue>,
    /// The installed companion plugins the config runs, by install name, whether or not a
    /// file configures them.
    pub companions: Vec<PluginConfig>,
    /// The installed provider plugins whose manifest declares `[config]`, with what their
    /// files set: what each child afkd starts for their actions is sent.
    pub provider_configs: Vec<PluginConfig>,
    /// The install names of every plugin import the config's files write, sorted, each
    /// once: the plugins a jailed body of this configuration may call. A configuration run
    /// beside others names each [`under`](Self::under) it, like a provider config.
    #[strip_spans(keep)]
    pub plugin_imports: Vec<String>,
    /// The `runs_dir` root every service's run tree lives under; `None` anchors runs on the
    /// afkd home.
    pub runs_dir: Option<RunsDirSetting>,
    /// The host-side `bind { … }` block, where the afkd server listens. Opaque here: the
    /// address parsing and binding are the wiring layer's.
    pub bind: Option<BindSetting>,
    /// The text of each plugin struct's `secret` field a value known at load holds (§16.3),
    /// which every run of the config masks. Not a span: what a run masks is its behaviour.
    #[strip_spans(keep)]
    pub secrets: Secrets,
}

impl Config {
    /// This config as the configuration `configuration` runs it, beside others on one daemon:
    /// each service, lane, agent, sandbox and proc it declares named under it
    /// ([`qualified`](crate::qualified)), so two configurations that both declare a `builder`
    /// run two, and each service's lane renamed with its queue. Each companion and provider
    /// config is named under it too, `develop/@acme/kanban`, so two configurations that set one
    /// plugin keep a settings entry and a companion each; whoever reads one finds the installed
    /// plugin by its [`unqualified`](crate::unqualified) name. A service whose working dir is
    /// relative works under `work_root`. The code, the namespaces and a service's `sandbox`
    /// keep the names the configuration wrote, which a run resolves within its own
    /// configuration. `runs_dir` and `bind` are left as they are: a daemon refuses a
    /// configuration that sets either before it gets here.
    #[must_use]
    pub fn under(mut self, configuration: &str, work_root: &Path) -> Self {
        let rename = |name: &mut String| *name = crate::qualified(Some(configuration), name);
        for service in &mut self.services {
            rename(&mut service.name);
            service.configuration = Some(configuration.to_owned());
            if let Some(queue) = &mut service.queue {
                rename(&mut queue.name);
            }
            if service.root.is_relative() {
                let mut root = work_root.to_path_buf();
                root.extend(
                    service
                        .root
                        .components()
                        .filter(|part| *part != Component::CurDir),
                );
                service.root = root;
            }
        }
        for queue in &mut self.queues {
            rename(&mut queue.name);
        }
        for agent in &mut self.agents {
            rename(&mut agent.name);
            agent.configuration = Some(configuration.to_owned());
        }
        for sandbox in &mut self.sandboxes {
            rename(&mut sandbox.name);
        }
        for workflow in &mut self.workflows {
            rename(&mut workflow.name);
        }
        for plugin in self.companions.iter_mut().chain(&mut self.provider_configs) {
            rename(&mut plugin.install);
        }
        for install in &mut self.plugin_imports {
            rename(install);
        }
        self
    }
}

/// A top-level `bind { … }` block: the server's listen settings, opaque, and the block's
/// source line.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct BindSetting {
    /// The block body, opaque to the core and read by the wiring layer.
    pub settings: SettingsTree,
    /// The block wrote `password nil`: the endpoint deliberately binds unauthenticated, and
    /// `settings` then carries no `password` entry, so nothing can mistake the sentinel for
    /// a value.
    #[strip_spans(keep)]
    pub password_none: bool,
    /// Source line of the `bind` keyword, for the duplicate diagnostic.
    #[strip_spans(span)]
    pub line: usize,
}

/// A top-level `runs_dir` directive: the path as written, const-substituted, and its
/// source line.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct RunsDirSetting {
    /// The run-root path as written.
    #[strip_spans(keep)]
    pub value: String,
    /// Source line of the directive, for the duplicate diagnostic.
    #[strip_spans(span)]
    pub line: usize,
}

/// A proc (reference §6), lowered: its identity and its code.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans, Serialize, Deserialize)]
pub struct Workflow {
    /// The workflow's unique top-level name.
    #[strip_spans(keep)]
    pub name: String,
    /// The namespace split off `ns::name`; empty for a bare name.
    // Kept, not a span: a pure function of the kept `name`.
    #[strip_spans(keep)]
    pub namespace: String,
    /// Source line of the definition header.
    #[strip_spans(span)]
    pub line: usize,
    /// The proc's code, behind an `Arc` because it is cloned with every model clone and
    /// never mutated after lowering.
    pub code: Arc<crate::ir::Code>,
    /// What the proc is as an agent's tool (§9.8), for each set of parameters an `fn.partial`
    /// of it sets: the cards a run finds a proc value's tool by. Kept, not a span: the text
    /// of an error is what a run says.
    #[strip_spans(keep)]
    pub tools: Vec<crate::tool::ProcTool>,
}

/// Which per-service lifecycle verb an `afkd.*` service action sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleAction {
    /// Re-arms a stopped service; a no-op if it is running.
    Start,
    /// Drains, cleans up and parks a running service.
    Stop,
    /// Stops a service and re-arms it on the `Stopped` edge.
    Restart,
    /// Forces one run of a service, as the `[t]` key does.
    Trigger,
}

impl LifecycleAction {
    /// The verb's keyword, the single source of the four strings.
    #[must_use]
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Start => "afkd_start",
            Self::Stop => "afkd_stop",
            Self::Restart => "afkd_restart",
            Self::Trigger => "afkd_trigger",
        }
    }
}

/// One environment binding in an `env` baseline or scope: a name and its value.
#[derive(Clone, PartialEq, Eq, StripSpans)]
pub struct EnvBinding {
    /// The environment variable name.
    #[strip_spans(keep)]
    pub name: String,
    /// The binding's value, used verbatim.
    #[strip_spans(keep)]
    pub value: String,
    /// Source line of the binding.
    #[strip_spans(span)]
    pub line: usize,
}

// Leaves out the value, which may carry a credential.
impl std::fmt::Debug for EnvBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvBinding")
            .field("name", &self.name)
            .field("line", &self.line)
            .finish_non_exhaustive()
    }
}

/// A service: a working location, a [`Trigger`], and its code slots: `init` once at
/// start, the run body each run, `cleanup` once at stop, and the trigger's hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The service's unique top-level name.
    pub name: String,
    /// The configuration the name is declared under, set by [`Config::under`] and `None` for a
    /// daemon running its own files. The name alone cannot say: a package path holds `/` too,
    /// so `harbor/webapp.build_service` is no configuration `harbor`'s.
    pub configuration: Option<String>,
    /// Source line of the definition header.
    pub line: usize,
    /// The source file the service was defined in, named as the load's findings name it, so
    /// a diagnostic can render `path:line`.
    pub file: PathBuf,
    /// Working location (`work_dir`); defaults to `.`.
    pub root: PathBuf,
    /// The single trigger that runs this service.
    pub trigger: Trigger,
    /// Whether the service arms at boot; `false` seeds it parked `Stopped` without running
    /// `init`. Consulted once: a manual `Start` always arms.
    pub autostart: bool,
    /// Whether a successful keyless run keeps its run dir; a faulted one is always kept.
    /// `true` is `keep_runs Always`; `false`, the default, is `keep_runs On_Fail`.
    /// Read on every run, so a reload that flips it marks the running service stale.
    pub persist_runs: bool,
    /// Whether the first faulted run stops the service, parking it `Stopped` as
    /// `afkd.stop(self)` would. Only the run body: `init` keeps its crash gate and a
    /// `cleanup` fault stays best-effort. Baked into the retained runner, so flipping it
    /// marks the running service stale.
    pub stop_on_error: bool,
    /// The service-level environment baseline, beneath any enclosing `env.vars` scope.
    pub env: Vec<EnvBinding>,
    /// The whole-service sandbox, or `None`: sugar that wraps every body in an outermost
    /// sandbox scope, so it composes by the meet with any inner one and never widens it.
    pub sandbox: Option<String>,
    /// The cross-service lane this service's runs take, or `None`; `init`/`cleanup` do not
    /// take it. The [`QueuePriority`] and the weight ride here because they are the service's
    /// own place on the lane. Stored resolved, unlike `sandbox`.
    pub queue: Option<QueueRef>,
    /// The body run once at service start, before the trigger arms; its fault keeps the
    /// trigger from arming.
    pub init: Option<Arc<crate::ir::Code>>,
    /// The run body, run on each trigger run.
    pub on_trigger: Option<Arc<crate::ir::Code>>,
    /// The body run once at service stop, on every exit path, even after a failed `init`, so
    /// it must tolerate a half-initialized state. Its fault is only logged.
    pub cleanup: Option<Arc<crate::ir::Code>>,
    /// The trigger's hook slots the service fills, in source order: bodies the trigger runs
    /// around a claim.
    pub hooks: Vec<TriggerHook>,
    /// The dashboard group this service renders under: its namespace, empty for none. Part
    /// of the qualified identity, so re-namespacing a running service orphans it and adds a
    /// new one rather than marking it stale.
    pub group: String,
    /// The service's own sentence, the `About` band of its info page; empty for none.
    /// Cosmetic, not identity: a reload that changes it repaints the card without restaging.
    pub description: String,
    /// The elastic pool this service is copy 0 of (`instances n(N)` above 1, or the pool an
    /// `on` pattern gives a machine), or `None`; an `each(LIST)` copy is no pool and has
    /// none. One of the two leaks of `instances` past validation, because the app's pool
    /// controller mints and retires copies at run time, and a joined machine starts the
    /// copies of a [`PoolSpec::PerConfig`] pool when the server asks. Semantic, so
    /// `n(3) → n(4)` marks the running copy stale.
    pub pool: Option<PoolSpec>,
    /// The patterns of `instances on({…})`, or empty for any other form. A service with
    /// patterns runs on the machines one of them matches, each with the copies of its
    /// entry, which [`machine_copies`] resolves by the machine's name and the app places by:
    /// a pool of its count for `n(N)`, every copy of its list for `each(LIST)`.
    pub on: Vec<MachinePattern>,
}

impl Service {
    /// Every body the service carries, in slot order, the ones not written left out.
    pub fn bodies(&self) -> impl Iterator<Item = &crate::ir::Code> {
        [&self.init, &self.on_trigger, &self.cleanup]
            .into_iter()
            .chain(self.hooks.iter().map(|hook| &hook.body))
            .flatten()
            .map(Arc::as_ref)
    }
}

/// The trigger hook slots the daemon runs: `on_claim` after the plugin claims a unit, and the
/// one of `on_done`, `on_park` or `on_fail` the run's outcome picks after its `finish`.
pub const HOOK_SLOTS: [&str; 4] = ["on_claim", "on_done", "on_park", "on_fail"];

/// One trigger hook slot a service fills: its name and its body.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct TriggerHook {
    /// The slot, `on_claim` … `on_fail`.
    #[strip_spans(keep)]
    pub name: String,
    /// The code the trigger runs at the slot's moment; `None` when it holds no statements.
    pub body: Option<Arc<crate::ir::Code>>,
}

/// How a service's copies are sized, on [`Service::pool`]: an elastic pool, which starts
/// with one copy, starts the next whenever none is idle, and stops an idle copy past the
/// cool-down while another is idle, never past its ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolSpec {
    /// `instances n(N)`: one pool of up to N copies in the whole configuration. A machine of
    /// its own grows it; on a joined machine its `.0` is placed as a single copy is, and
    /// every other copy runs only where the server asks.
    PerConfig(usize),
    /// A pool of up to N copies on one machine, the N of the `on` pattern that matches the
    /// machine. Each machine grows its own.
    PerMachine(usize),
}

impl PoolSpec {
    /// The most copies the pool may hold.
    #[must_use]
    pub fn ceiling(self) -> usize {
        match self {
            Self::PerConfig(n) | Self::PerMachine(n) => n,
        }
    }
}

/// How many copies a service runs and what tells them apart: an elastic pool's ceiling, or
/// one fixed copy per string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Copies {
    /// `n(N)`: a pool of up to N copies. The form of a service without `instances`, at a
    /// count of 1.
    N(usize),
    /// `each(LIST)`: one fixed copy per string, no pool. A string that stands twice is two
    /// copies, each reading it as `run.instance`.
    Each(Vec<String>),
}

impl Copies {
    /// How many copies it asks for: N, or the length of the list.
    #[must_use]
    pub fn count(&self) -> usize {
        match self {
            Self::N(count) => *count,
            Self::Each(strings) => strings.len(),
        }
    }
}

/// A service's `instances` setting, the form it is written in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Instances {
    /// `n(N)` or `each(LIST)`: the copies of the configuration.
    Copies(Copies),
    /// `on({"<pattern>": n(N) or each(LIST), …})`: the copies each machine a pattern
    /// matches runs, none on a machine none matches.
    On(Vec<MachinePattern>),
}

/// One entry of `instances on({…})`: a machine-name pattern and the copies of each machine
/// it matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinePattern {
    /// The machine's name, in which `*` stands for any run of characters.
    pub pattern: String,
    /// The copies on a machine the pattern matches.
    pub copies: Copies,
}

/// The copies a machine named `name` runs for `patterns`, or `None` when no pattern matches
/// it and the service is not its. Of the patterns that match, the one with the most
/// characters other than `*` wins, and the first written wins a tie. Matching is
/// case-sensitive.
#[must_use]
pub fn machine_copies<'a>(patterns: &'a [MachinePattern], name: &str) -> Option<&'a Copies> {
    let mut best: Option<(usize, &Copies)> = None;
    for entry in patterns {
        if !pattern_matches(&entry.pattern, name) {
            continue;
        }
        let specific = entry.pattern.chars().filter(|&c| c != '*').count();
        if best.is_none_or(|(most, _)| specific > most) {
            best = Some((specific, &entry.copies));
        }
    }
    best.map(|(_, copies)| copies)
}

/// The copies of `source` that `each(LIST)` runs, one per string of `strings`, in order. A
/// list of one keeps the source's name; otherwise copy k is named by [`instance_name`] from
/// the source's base, the name without a `.0` it already carries, so a service the app
/// already named `.0` is not named twice. Each copy's [`ENV_INSTANCE`] holds its string, and
/// none is pooled: `each` is a fixed copy, not a pool.
#[must_use]
pub fn each_copies(source: &Service, strings: &[String]) -> Vec<Service> {
    let base = instance_base(&source.name).unwrap_or(&source.name);
    strings
        .iter()
        .enumerate()
        .map(|(index, string)| {
            let mut copy = source.clone();
            if strings.len() > 1 {
                copy.name = instance_name(base, index);
            }
            copy.pool = None;
            match copy.env.iter_mut().find(|b| b.name == ENV_INSTANCE) {
                Some(binding) => binding.value.clone_from(string),
                None => copy.env.push(EnvBinding {
                    name: ENV_INSTANCE.to_owned(),
                    value: string.clone(),
                    line: source.line,
                }),
            }
            copy
        })
        .collect()
}

/// Whether `pattern`, in which `*` stands for any run of characters, matches all of `name`.
fn pattern_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut at_pattern, mut at_name) = (0, 0);
    // Where the last `*` stood and how much of the name it has taken, to retry with more.
    let mut star: Option<(usize, usize)> = None;
    while at_name < name.len() {
        if pattern.get(at_pattern) == Some(&'*') {
            star = Some((at_pattern, at_name));
            at_pattern += 1;
        } else if pattern.get(at_pattern) == Some(&name[at_name]) {
            at_pattern += 1;
            at_name += 1;
        } else if let Some((star_at, taken)) = star {
            at_pattern = star_at + 1;
            at_name = taken + 1;
            star = Some((star_at, taken + 1));
        } else {
            return false;
        }
    }
    pattern[at_pattern..].iter().all(|&c| c == '*')
}

/// The env var each instance copy carries, what `run.instance` reads: its own index under
/// `n(N)`, its own string under `each(LIST)`. Public because the app's pool controller
/// rewrites it when it mints a copy. There is no count beside it for a pool, whose size
/// changes.
pub const ENV_INSTANCE: &str = "AFKD_INSTANCE";

/// The inclusive upper bound on the count of `n(N)` and of each `on` entry's `n(N)`, a
/// pool's ceiling, and on the length of an `each(LIST)`'s list.
pub const MAX_INSTANCES: usize = 10;

/// The name of a service's instance copy, `<base>.<index>` from index 0: the one naming
/// rule, shared by the load-time name of a pool's `.0` and its runtime mint (or a joined
/// machine's start of a copy the server asked for) so they cannot drift. A service with a
/// count of 1 keeps its bare name.
#[must_use]
pub fn instance_name(base: &str, index: usize) -> String {
    format!("{base}.{index}")
}

/// A name split into the base it would be a copy of and its index, `worker.7` into
/// `("worker", 7)`, or `None`: [`instance_name`]'s inverse and the one parser of the
/// rule. Only a name a mint could produce is instance-shaped, so a padded `worker.01` or
/// an out-of-range `worker.10` is ordinary, and validate reserves exactly `.0` to `.9`.
/// Works on full names, `ops::worker.1` giving `ops::worker`.
#[must_use]
pub fn instance_split(name: &str) -> Option<(&str, usize)> {
    let (base, tail) = name.rsplit_once('.')?;
    let index: usize = tail.parse().ok()?;
    let canonical = !base.is_empty() && tail == index.to_string();
    (canonical && index < MAX_INSTANCES).then_some((base, index))
}

/// The base a name would be a copy of, or `None`: [`instance_split`] without the index.
#[must_use]
pub fn instance_base(name: &str) -> Option<&str> {
    instance_split(name).map(|(base, _)| base)
}

/// Every live member of `base`'s instance family, in index order: `base` itself when
/// live, and each `base.<index>` in `names`. Defined lexically, so a pool of either form
/// reads alike.
///
/// A family is anchored on its copy 0, the bare `base` or `base.0`; with neither the
/// answer is empty even if other copies are present. `base` matches folded, while members
/// keep the spelling `names` carried, so what a caller prints is the daemon's own.
pub fn instance_family<'a>(base: &str, names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let base_fold = crate::fold_name(base);
    let mut members: Vec<(usize, &str)> = names
        .filter_map(|name| {
            if crate::fold_name(name) == base_fold {
                return Some((0, name));
            }
            let (copy_of, index) = instance_split(name)?;
            (crate::fold_name(copy_of) == base_fold).then_some((index, name))
        })
        .collect();
    if !members.iter().any(|&(index, _)| index == 0) {
        return Vec::new();
    }
    members.sort_unstable();
    members
        .into_iter()
        .map(|(_, name)| name.to_owned())
        .collect()
}

/// A named, reusable confinement policy. Its body is an uninterpreted [`SettingsTree`];
/// the `afkd-sandbox` crate validates and composes its intent keys.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Sandbox {
    /// The sandbox's unique top-level name.
    #[strip_spans(keep)]
    pub name: String,
    /// The namespace split off `ns::name`; empty for a bare name.
    // Kept, not a span: a pure function of the kept `name`.
    #[strip_spans(keep)]
    pub namespace: String,
    /// Source line of the definition header.
    #[strip_spans(span)]
    pub line: usize,
    /// The source file the sandbox was defined in, so a diagnostic can render `path:line`.
    // A span too: the same policy written in a different file is the same policy.
    #[strip_spans(span)]
    pub file: PathBuf,
    /// The confinement policy, never inspected by the core.
    pub policy: SettingsTree,
    /// The sandbox's merged order, which the const pass reads to tell a const declared
    /// later from one declared earlier; a span, so it never affects equality.
    #[strip_spans(span)]
    pub order: usize,
}

/// One installed companion plugin a config runs, or provider plugin with a config schema,
/// and what its file sets: the values as written, in source order, with no line, so a
/// reload compares by value and a comment is not a change.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct PluginConfig {
    /// Its install name, `@scope/name`.
    #[strip_spans(keep)]
    pub install: String,
    /// What its file sets, key by key; empty with no file, or with no config schema.
    #[strip_spans(keep)]
    pub settings: Vec<(String, crate::ir::SettingValue)>,
}

/// The inclusive upper bound on a lane's capacity, which the engine and the daemon clamp
/// against.
pub const MAX_QUEUE_CAPACITY: usize = 32;

/// The inclusive upper bound on a place's weight on a lane; its lower bound is 1.
pub const MAX_QUEUE_WEIGHT: u32 = 1000;

/// A named cross-service mutual-exclusion lane, at most [`capacity`](Self::capacity) runs
/// wide. The capacity is the shared thing's property, so it lives here; the priority and
/// the weight are each service's, on its [`QueueRef`]. A declaration is required so a
/// misspelt reference is a load-time fault rather than a private lane of one, and so names
/// go through namespace resolution.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans, Serialize, Deserialize)]
pub struct Queue {
    /// The queue's unique top-level name.
    #[strip_spans(keep)]
    pub name: String,
    /// The namespace split off `ns::name`; empty for a bare name.
    // Kept, not a span: a pure function of the kept `name`.
    #[strip_spans(keep)]
    pub namespace: String,
    /// How many runs may hold this lane at once, `1` by default; `0` is a declared pause.
    /// Kept, not a span: the reload's span-blind fast path would otherwise swallow a widen.
    #[strip_spans(keep)]
    pub capacity: usize,
    /// Source line of the declaration.
    #[strip_spans(span)]
    pub line: usize,
    /// The source file the queue was declared in.
    // A span too: the same lane declared in a different file is the same lane.
    #[strip_spans(span)]
    pub file: PathBuf,
    /// The queue's declaration order; a span, so it never affects equality.
    #[strip_spans(span)]
    pub order: usize,
}

/// How badly a service wants a lane it shares. Three levels: a lane holds at most one
/// waiter per service, so a fourth would only pay off for four services needing a strict
/// order, which wants separate lanes. Words, because a numeric rank's direction must be
/// memorised. The declaration order is the [`Ord`] the lane compares waiters on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum QueuePriority {
    /// Behind everything else waiting; granted only when no lane-mate wants it.
    Low,
    /// The level a bare `queue NAME` carries.
    #[default]
    Normal,
    /// Ahead of everything else waiting, however late it arrived.
    High,
}

impl QueuePriority {
    /// Every level, lowest first: the members of the language's `afkd.Priority`.
    pub const ALL: [Self; 3] = [Self::Low, Self::Normal, Self::High];

    /// The level `word` spells, or `None`.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        match word {
            "Low" => Some(Self::Low),
            "Normal" => Some(Self::Normal),
            "High" => Some(Self::High),
            _ => None,
        }
    }

    /// The word this level is spelled with in config.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Normal => "Normal",
            Self::High => "High",
        }
    }
}

/// A service's place on a lane: the queue it joined, how badly it wants it and its share
/// within that level. One value, because none of it means anything alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRef {
    /// The lane's name, stored resolved, so a bare cross-namespace reference and its
    /// qualified spelling are the same lane at run time.
    pub name: String,
    /// The level this service waits at; only waiters on the same lane are compared.
    pub priority: QueuePriority,
    /// Its share of the lane against lane-mates at the same level, `1..=MAX_QUEUE_WEIGHT`.
    pub weight: NonZeroU32,
}

/// A generic, vendor-blind trigger shell: the `kind` to route by and an opaque
/// [`SettingsTree`] its provider validates at construction.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Trigger {
    /// The trigger kind, such as `"interval"`.
    #[strip_spans(keep)]
    pub kind: String,
    /// Source line the trigger appears on.
    #[strip_spans(span)]
    pub line: usize,
    /// The trigger's settings, interpreted by its provider.
    pub settings: SettingsTree,
}

/// A generic, vendor-blind agent shell: its name, the launcher kind to route by, the
/// core-guaranteed deadline and skills, and an opaque [`SettingsTree`] its provider
/// interprets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// The agent's unique top-level name.
    pub name: String,
    /// The configuration the name is declared under, set by [`Config::under`]; `None` for a
    /// daemon running its own files.
    pub configuration: Option<String>,
    /// The namespace split off `ns::name`; empty for a bare name.
    pub namespace: String,
    /// Source line of the definition header.
    pub line: usize,
    /// The source file the agent was defined in, named as the load's findings name it, so a
    /// diagnostic can render `path:line`.
    pub file: PathBuf,
    /// Launcher kind; empty when unset, so the core stores no vendor token.
    pub worker_kind: String,
    /// Maximum running time, one hour by default, raced against every worker run.
    pub timeout: Duration,
    /// The named skills this agent draws on, typed out of the worker settings so the engine
    /// can stage them without inspecting vendor keys.
    pub skills: Vec<String>,
    /// The agent's remaining settings, interpreted by the worker provider.
    pub settings: SettingsTree,
    /// A plugin agent's settings as the checker typed them, in source order, with no line:
    /// what its worker sends the plugin as JSON. Empty for a declared kind.
    pub plugin_settings: Vec<(String, crate::ir::SettingValue)>,
    /// The shape its reply is decoded into: none from the load, since an agent takes no reply
    /// type, and the one a call names, `ask critic[T](…)`, on the copy a send runs; `None`
    /// for text.
    pub reply: Option<crate::reply::ReplyShape>,
    /// The procs it calls as tools, its `~tools` (reference §7.6), each with the proc an
    /// `fn.partial` set values of; empty for an agent made with none.
    pub tools: Vec<crate::tool::Tool>,
    /// The declaration of its kind, which a call to it lowers its settings by (§9.3); `None`
    /// for a plugin's kind.
    #[serde(deserialize_with = "crate::interned::agent_decl_opt")]
    pub declared: Option<&'static crate::agent::AgentDecl>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_env_binding_debug_names_the_variable_without_its_value() {
        let binding = EnvBinding {
            name: "LINEAR_TOKEN".into(),
            value: "lin_api_9fQ2vX7tR4kLmN8pZ3wY".into(),
            line: 12,
        };
        let printed = format!("{binding:?}");
        assert!(printed.contains("\"LINEAR_TOKEN\""), "{printed}");
        assert!(
            !printed.contains("lin_api_9fQ2vX7tR4kLmN8pZ3wY"),
            "{printed}"
        );
    }

    /// Every definition a configuration declares reads under its name, and the lane a service
    /// takes with it. What its code wrote, its namespaces and a service's `sandbox` stay as
    /// written, the default working dir moves under the configuration's own root, and an
    /// absolute one stays.
    #[test]
    fn a_config_under_a_configuration_names_each_definition_under_it() {
        let src = r#"import "afkd"; import "svc:interval"; import "ai:claude"

// 監視 — the lane both builders share
heavy :: queue { capacity 2 }
strict :: jail { network [] }
reviewer :: agent(claude) { model "opus" }

helper :: proc() {
  _ = ask reviewer("レビュー — look again")
}

builder :: service(interval) {
  every   1m
  queue   heavy
  jail    strict
  on_run proc(run: afkd.Run) {
    helper()
  }
}

nightly :: service(interval) {
  every    1h
  work_dir "/srv/repo"
  on_run proc(run: afkd.Run) {
    $ echo "ジョブ"
  }
}
"#;
        let mut config = crate::testload::v2(&[("daemon.afk", src)]);
        let title = |text: &str| {
            vec![(
                "title".to_owned(),
                crate::ir::SettingValue::Value(crate::Value::Str(text.into())),
            )]
        };
        config.companions.push(PluginConfig {
            install: "@acme/webui".to_owned(),
            settings: title("監視 — \"web\"\nline 2"),
        });
        config.provider_configs.push(PluginConfig {
            install: "@acme/kanban".to_owned(),
            settings: title("開発 ✓"),
        });
        config.plugin_imports.push("@acme/kanban".to_owned());
        let work_root = Path::new("/var/lib/afkd/runs/develop/.work");
        let under = config.clone().under("develop", work_root);
        assert_eq!(under.plugin_imports, ["develop/@acme/kanban"]);

        let services: Vec<_> = under.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(services, ["develop/builder", "develop/nightly"]);
        let builder = &under.services[0];
        assert_eq!(
            builder.queue.as_ref().map(|queue| queue.name.as_str()),
            Some("develop/heavy")
        );
        assert_eq!(builder.sandbox.as_deref(), Some("strict"));
        assert_eq!(builder.configuration.as_deref(), Some("develop"));
        assert_eq!(config.services[0].configuration, None);
        assert_eq!(builder.root, work_root);
        assert_eq!(builder.on_trigger, config.services[0].on_trigger);
        let nightly = &under.services[1];
        assert_eq!(nightly.root, Path::new("/srv/repo"));
        assert_eq!(nightly.group, config.services[1].group);
        assert_eq!(under.queues[0].name, "develop/heavy");
        assert_eq!(under.queues[0].namespace, config.queues[0].namespace);
        assert_eq!(under.sandboxes[0].name, "develop/strict");
        assert_eq!(under.agents[0].name, "develop/reviewer");
        assert_eq!(under.agents[0].configuration.as_deref(), Some("develop"));
        assert_eq!(config.agents[0].configuration, None);
        assert_eq!(under.workflows[0].name, "develop/helper");
        assert_eq!(under.workflows[0].code, config.workflows[0].code);
        assert_eq!(under.companions[0].install, "develop/@acme/webui");
        assert_eq!(under.companions[0].settings, config.companions[0].settings);
        assert_eq!(under.provider_configs[0].install, "develop/@acme/kanban");
        assert_eq!(
            under.provider_configs[0].settings,
            config.provider_configs[0].settings
        );
        assert_eq!(under.runs_dir, config.runs_dir);
    }

    #[test]
    fn queue_priority_orders_low_normal_high_and_defaults_to_normal() {
        assert!(QueuePriority::Low < QueuePriority::Normal);
        assert!(QueuePriority::Normal < QueuePriority::High);
        // A bare `queue NAME` buys this one — the whole compatibility claim.
        assert_eq!(QueuePriority::default(), QueuePriority::Normal);

        // The words are exactly three, matched whole and case-sensitively like every
        // other closed vocabulary in the language.
        for (word, level) in [
            ("Low", Some(QueuePriority::Low)),
            ("Normal", Some(QueuePriority::Normal)),
            ("High", Some(QueuePriority::High)),
            ("Medium", None),
            ("HIGH", None),
            ("high", None),
            ("", None),
            (" Low", None),
            ("50", None),
        ] {
            assert_eq!(QueuePriority::from_word(word), level, "`{word}`");
        }

        // `word` is the inverse: every level spells the word it parses from, and the
        // three spellings are pinned as literals so a re-spelling is a deliberate edit
        // rather than a silent one that still round-trips.
        for (level, word) in [
            (QueuePriority::Low, "Low"),
            (QueuePriority::Normal, "Normal"),
            (QueuePriority::High, "High"),
        ] {
            assert_eq!(level.word(), word, "{level:?}");
            assert_eq!(QueuePriority::from_word(level.word()), Some(level));
        }
        let mut sorted = QueuePriority::ALL;
        sorted.sort();
        assert_eq!(sorted, QueuePriority::ALL, "`ALL` runs lowest first");
    }

    #[test]
    fn instance_base_reads_back_exactly_what_instance_name_mints() {
        // The round trip, over every index a mint really produces — including a base that
        // already carries a `.` (only the **last** one is the suffix), a namespaced and a
        // PascalCase base, and a non-ASCII base, which the language's quoted names allow.
        for base in [
            "bosse",
            "ops.bosse",
            "a.b",
            "städare",
            "shard_worker",
            "Afkd.Develop",
        ] {
            for index in 0..MAX_INSTANCES {
                let name = instance_name(base, index);
                assert_eq!(instance_split(&name), Some((base, index)), "{name}");
                assert_eq!(instance_base(&name), Some(base), "{name}");
            }
        }
        // And the shapes no mint produces: a bare name, a non-digit tail, an empty half
        // either side, a digit-led tail with a letter, a non-ASCII digit, a padded index,
        // an index at the cap, and v1's retired `+` suffix.
        for name in [
            "bosse", "bosse.x", "bosse.", ".0", "bosse.1x", "bosse.١", "bosse.01", "bosse.10",
            "bosse+1",
        ] {
            assert_eq!(instance_split(name), None, "{name}");
            assert_eq!(instance_base(name), None, "{name}");
        }
    }

    #[test]
    fn instance_family_gathers_the_copies_in_index_order() {
        let family = |base, names: &[&str]| instance_family(base, names.iter().copied());

        // The live table hands names in hash order and holds other services, other
        // families and near-misses (`bosse_2` is an ordinary authored name, `bosse.x` and
        // `bosse.10` are not instance-shaped, `bossey.1` is another family). The order is
        // the parsed index: `bosse.9` arrives first and `bosse.0` last.
        let live = [
            "bosse.9", "deploy", "bosse.2", "bosse_2", "bosse.x", "bossey.1", "bosse.10",
            "bosse.5", "bosse.1", "bosse.7", "bosse.3", "bosse.8", "bosse.4", "bosse.6", "bosse.0",
        ];
        assert_eq!(
            family("bosse", &live),
            [
                "bosse.0", "bosse.1", "bosse.2", "bosse.3", "bosse.4", "bosse.5", "bosse.6",
                "bosse.7", "bosse.8", "bosse.9",
            ]
        );
        // An ordinary service is a family of one — which is what makes every caller's
        // fan-out a no-op by default — and so is a bare base with no copies.
        assert_eq!(family("deploy", &live), ["deploy"]);
        assert_eq!(family("bosse", &["bosse", "deploy"]), ["bosse"]);
        // A family is anchored on its copy 0: without one, no copy is addressable through
        // it (a lone `worker.3` stays reachable by its own name only).
        assert_eq!(family("bossey", &live), Vec::<String>::new());
        assert_eq!(
            family("bosse", &["bosse.1", "bosse.2"]),
            Vec::<String>::new()
        );
        assert_eq!(family("nosuch", &live), Vec::<String>::new());
        assert_eq!(family("bosse", &[]), Vec::<String>::new());

        // Full names throughout — a namespaced copy rsplits to its full base, and a
        // global `bosse.2` is not `ops.bosse`'s copy.
        let namespaced = ["ops.bosse.0", "ops.bosse.1", "bosse.2", "ops.bosse.x"];
        assert_eq!(
            family("ops.bosse", &namespaced),
            ["ops.bosse.0", "ops.bosse.1"]
        );
        // A base that itself ends in `.<digits>` is only reachable as itself: `a.1` is
        // `a`'s copy, and `a.1.2` is `a.1`'s.
        let nested = ["a", "a.1", "a.1.2"];
        assert_eq!(family("a", &nested), ["a", "a.1"]);
        assert_eq!(family("a.1", &nested), ["a.1", "a.1.2"]);
    }

    /// The base is matched **folded**, so `afk stop afkd.develop` reaches a running
    /// `Afkd.Develop.0` — and the members come back in the **snapshot's** spellings,
    /// which is what makes the frame the caller mints land on the daemon's byte-exact
    /// lookup.
    #[test]
    fn instance_family_matches_its_base_across_case_and_answers_in_the_live_spelling() {
        let family = |base, names: &[&str]| instance_family(base, names.iter().copied());

        let live = [
            "Afkd.Develop.2",
            "Afkd.Develop.0",
            "Afkd.Develop.1",
            "deploy",
        ];
        for spelling in ["afkd.develop", "Afkd.Develop", "AFKD.DEVELOP"] {
            assert_eq!(
                family(spelling, &live),
                ["Afkd.Develop.0", "Afkd.Develop.1", "Afkd.Develop.2"],
                "addressed as `{spelling}`"
            );
        }
        // A non-ASCII name folds too, and a near-miss still misses.
        let wide = ["MÜNCHEN.Bereitstellung.0", "MÜNCHEN.Bereitstellung.1"];
        assert_eq!(
            family("münchen.bereitstellung", &wide),
            ["MÜNCHEN.Bereitstellung.0", "MÜNCHEN.Bereitstellung.1"]
        );
        assert_eq!(
            family("munchen.bereitstellung", &wide),
            Vec::<String>::new()
        );
        // The suffix is ASCII digits and is not part of the fold's business: copies with
        // no copy 0 live are still no family.
        assert_eq!(
            family("afkd.develop", &["Afkd.Develop.1"]),
            Vec::<String>::new()
        );
    }

    fn patterns(entries: &[(&str, usize)]) -> Vec<MachinePattern> {
        entries
            .iter()
            .map(|&(pattern, count)| MachinePattern {
                pattern: pattern.to_owned(),
                copies: Copies::N(count),
            })
            .collect()
    }

    /// The count of copies the pattern a machine named `name` takes gives, for patterns of
    /// `n(N)` entries.
    fn copies_of(patterns: &[MachinePattern], name: &str) -> Option<usize> {
        machine_copies(patterns, name).map(Copies::count)
    }

    #[test]
    fn machine_copies_matches_a_name_by_its_most_specific_pattern() {
        // An exact name, a prefix and the catch-all each match what they spell.
        let on = patterns(&[("alpha-7941", 1), ("delta-*", 2), ("*", 3)]);
        assert_eq!(copies_of(&on, "alpha-7941"), Some(1));
        assert_eq!(copies_of(&on, "delta-12"), Some(2));
        assert_eq!(copies_of(&on, "delta-"), Some(2));
        assert_eq!(copies_of(&on, "orbit"), Some(3));
        assert_eq!(copies_of(&patterns(&[("*", 4)]), ""), Some(4));

        // The most characters other than `*` win, wherever they were written.
        let on = patterns(&[("*", 1), ("delta-*", 2), ("delta-1*", 3), ("*-12", 4)]);
        assert_eq!(copies_of(&on, "delta-12"), Some(3));
        assert_eq!(copies_of(&on, "delta-2"), Some(2));
        assert_eq!(copies_of(&on, "alpha-12"), Some(4));
        assert_eq!(copies_of(&on, "alpha"), Some(1));

        // A `*` in the middle backtracks.
        let on = patterns(&[("a*b*c", 1)]);
        assert_eq!(copies_of(&on, "abbbc"), Some(1));
        assert_eq!(copies_of(&on, "a-b-b-c"), Some(1));
        assert_eq!(copies_of(&on, "a-b-b"), None);
    }

    #[test]
    fn machine_copies_gives_a_tie_to_the_first_written() {
        // `del*` and `*-12` hold three characters of their own beside the `*`, and `delta*`
        // and `*ta-12` five.
        let on = patterns(&[("del*", 2), ("*-12", 5), ("del*", 7)]);
        assert_eq!(copies_of(&on, "delta-12"), Some(2));
        let on = patterns(&[("*ta-12", 5), ("delta*", 2)]);
        assert_eq!(copies_of(&on, "delta-12"), Some(5));
        let on = patterns(&[("delta*", 2), ("*ta-12", 5)]);
        assert_eq!(copies_of(&on, "delta-12"), Some(2));
    }

    #[test]
    fn machine_copies_is_none_where_no_pattern_matches() {
        let on = patterns(&[("alpha-7941", 1), ("delta-*", 2)]);
        assert_eq!(copies_of(&on, "orbit"), None);
        // A pattern matches the whole name, and case counts.
        assert_eq!(copies_of(&on, "alpha-79410"), None);
        assert_eq!(copies_of(&on, "Alpha-7941"), None);
        assert_eq!(copies_of(&on, "DELTA-1"), None);
        assert_eq!(copies_of(&on, ""), None);
        assert_eq!(copies_of(&[], "orbit"), None);
    }

    #[test]
    fn machine_copies_reads_a_name_in_characters() {
        let on = patterns(&[("münchen-*", 2), ("*", 1)]);
        assert_eq!(copies_of(&on, "münchen-ä"), Some(2));
        assert_eq!(copies_of(&on, "munchen-ä"), Some(1));
        let on = patterns(&[("日本-?", 2), ("日本-*", 3)]);
        assert_eq!(copies_of(&on, "日本-語"), Some(3));
        assert_eq!(copies_of(&on, "日本-?"), Some(2));
    }

    fn service_named(name: &str) -> Service {
        Service {
            name: name.to_owned(),
            configuration: None,
            line: 7,
            file: PathBuf::from("main.afk"),
            root: PathBuf::from("."),
            trigger: Trigger {
                kind: "manual".to_owned(),
                line: 7,
                settings: SettingsTree::default(),
            },
            autostart: true,
            persist_runs: false,
            stop_on_error: false,
            env: Vec::new(),
            sandbox: None,
            queue: None,
            init: None,
            on_trigger: None,
            cleanup: None,
            hooks: Vec::new(),
            group: String::new(),
            description: String::new(),
            pool: Some(PoolSpec::PerMachine(3)),
            on: Vec::new(),
        }
    }

    fn strings(each: &[&str]) -> Vec<String> {
        each.iter().map(ToString::to_string).collect()
    }

    fn instance_of(service: &Service) -> Vec<&str> {
        service
            .env
            .iter()
            .filter(|binding| binding.name == ENV_INSTANCE)
            .map(|binding| binding.value.as_str())
            .collect()
    }

    #[test]
    fn each_copies_names_a_copy_by_its_place_and_gives_it_its_string() {
        // A string that stands twice is a copy of its own, named by its place.
        let copies = each_copies(&service_named("f"), &strings(&["a", "a", "b"]));
        let seen: Vec<_> = copies
            .iter()
            .map(|copy| (copy.name.as_str(), instance_of(copy), copy.pool))
            .collect();
        assert_eq!(
            seen,
            [
                ("f.0", vec!["a"], None),
                ("f.1", vec!["a"], None),
                ("f.2", vec!["b"], None),
            ]
        );
        assert!(copies.iter().all(|copy| copy.env[0].line == 7));

        // A list of one keeps the plain name.
        let copies = each_copies(&service_named("g"), &strings(&["solo"]));
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].name, "g");
        assert_eq!(instance_of(&copies[0]), ["solo"]);
        assert_eq!(copies[0].pool, None);

        // A qualified name already carrying `.0` is not named twice.
        let copies = each_copies(&service_named("develop/h.0"), &strings(&["a", "b"]));
        let names: Vec<_> = copies.iter().map(|copy| copy.name.as_str()).collect();
        assert_eq!(names, ["develop/h.0", "develop/h.1"]);

        // A binding already there is rewritten, not repeated.
        let mut source = service_named("h.0");
        source.env.push(EnvBinding {
            name: ENV_INSTANCE.to_owned(),
            value: "0".to_owned(),
            line: 3,
        });
        let copies = each_copies(&source, &strings(&["x", "y"]));
        assert_eq!(instance_of(&copies[0]), ["x"]);
        assert_eq!(instance_of(&copies[1]), ["y"]);
        assert_eq!(copies[1].env[0].line, 3);
    }

    #[test]
    fn an_agent_round_trips_through_serde_json_with_its_declaration() {
        use crate::consts::{ProcRef, Value};
        use crate::reply::{ReplyShape, Shape};
        use crate::settings::{SettingsEntry, SettingsValue};
        use crate::tool::{Tool, ToolDef};

        let shape = ReplyShape {
            shown: "int".to_owned(),
            root: Shape::Int,
            structs: Vec::new(),
            enums: Vec::new(),
        };
        let entry = |key: &str, line: usize, value: Option<SettingsValue>| SettingsEntry {
            key: key.to_owned(),
            line,
            value,
            block: None,
        };
        let agent = Agent {
            name: "reviewer".to_owned(),
            configuration: None,
            namespace: "team".to_owned(),
            line: 4,
            file: PathBuf::from("team/agents.afk"),
            worker_kind: "claude".to_owned(),
            timeout: Duration::from_secs(3600),
            skills: strings(&["code/review"]),
            settings: SettingsTree::from_entries(vec![
                entry("model", 5, Some(SettingsValue::Scalar("opus".to_owned()))),
                entry(
                    "allow",
                    6,
                    Some(SettingsValue::List(strings(&["Bash", "Read"]))),
                ),
                entry("flag", 7, None),
            ]),
            plugin_settings: vec![(
                "board".to_owned(),
                crate::ir::SettingValue::Value(Value::Str("https://x".to_owned())),
            )],
            reply: Some(shape.clone()),
            tools: vec![Tool {
                def: ToolDef {
                    name: "run_check".to_owned(),
                    description: "Runs the check.".to_owned(),
                    input: shape,
                    required: vec![true, false],
                    returns: None,
                },
                proc: Value::Proc(ProcRef::Named("run_check".to_owned())),
            }],
            declared: Some(&crate::agent::fixture()[0]),
        };
        let text = serde_json::to_string(&agent).unwrap();
        let read: Agent = serde_json::from_str(&text).unwrap();
        assert_eq!(read, agent);
        let again: Agent = serde_json::from_str(&text).unwrap();
        assert!(std::ptr::eq(
            read.declared.unwrap(),
            again.declared.unwrap()
        ));
    }

    #[test]
    fn a_pools_ceiling_is_its_count() {
        assert_eq!(PoolSpec::PerConfig(3).ceiling(), 3);
        assert_eq!(PoolSpec::PerMachine(2).ceiling(), 2);
    }
}
