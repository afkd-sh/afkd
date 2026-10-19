//! Plain value types describing a loaded configuration.
//!
//! These carry *plain values* only. An agent's worker-specific settings live in a
//! generic [`SettingsTree`] the configuration neither interprets nor validates —
//! each provider reads its own settings later (per ADR-0006 §4/§5). The model has
//! no parsing logic and performs no I/O, and it names no vendor.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use afkd_config_derive::StripSpans;

use crate::keymap::Keymap;
use crate::settings::SettingsTree;

/// A fully loaded and validated configuration.
///
/// Definitions are stored in the order they were encountered (with included
/// files spliced in at their reference point).
#[derive(Debug, Clone, Default, PartialEq, Eq, StripSpans)]
pub struct Config {
    /// Reusable, named workflows that other definitions invoke by name.
    pub workflows: Vec<Workflow>,
    /// Services the run mode supervises, one trigger each.
    pub services: Vec<Service>,
    /// Named, pre-tuned agents that workflow steps invoke by name.
    pub agents: Vec<Agent>,
    /// Named, reusable confinement policies that an `in_sandbox NAME` scoping
    /// step points at by name (ADR-0008 §3 / ADR-0015 §2). The policy body is a
    /// vendor-blind [`SettingsTree`] the core never interprets.
    pub sandboxes: Vec<Sandbox>,
    /// Named cross-service mutual-exclusion lanes, declared by a bodyless top-level
    /// `queue NAME` and joined by a service's `queue NAME` property. The declaration
    /// carries no property — it exists so an undefined reference faults at load and so
    /// the name resolves through namespaces (ADR-0072/0073).
    pub queues: Vec<Queue>,
    /// The `plugin NAME { … }` blocks configuring the installed **companion**
    /// plugins the daemon runs alongside itself (ADR-0082 §1), in encounter order.
    /// The body is a vendor-blind [`SettingsTree`] — config-core recognises no key
    /// inside one and does not know what is installed, exactly as it stores a
    /// [`Sandbox`]'s policy; the app layer resolves the name against the plugin tier
    /// and judges the keys against the manifest's `[config]` vocabulary.
    pub plugins: Vec<PluginBlock>,
    /// The installed **companion** plugins a **v2** config runs (lang-v2 §16.1/§16.4),
    /// by install name: every one installed, whether or not a file configures it.
    /// Always empty for a v1 config, whose companions are its [`plugins`](Self::plugins)
    /// blocks.
    pub companions: Vec<Companion>,
    /// The process-global root under which every service's run tree lives,
    /// declared by the top-level `runs_dir <path>` directive; `None` (the
    /// default) when omitted, in which case the app anchors runs on the afkd
    /// home's `.afkd/runs`. The value is a raw path (bare or quoted), stored with
    /// its source line and const-substituted (`@{HOME}`) like a `work_dir`; the
    /// app resolves it to each service's `<runs_dir>/<service>` scratch root.
    pub runs_dir: Option<RunsDirSetting>,
    /// The host-side `bind { … }` block declaring where the afkd server listens for
    /// clients (ADR-0060); `None` (the default) when omitted. **Opaque**: the config
    /// stores the block body as a vendor-blind [`SettingsTree`] plus its source line
    /// and interprets no key — exactly as a [`Sandbox`] stores its policy — because
    /// the address parsing, required-field shape, and socket binding live in the
    /// wiring layer, not config-core.
    pub bind: Option<BindSetting>,
    /// The client-side `top { … }` block declaring which server the local `afkd top`
    /// client connects to (ADR-0060); `None` (the default) when omitted. Stored
    /// **opaquely**, exactly like [`bind`](Config::bind) — the endpoint parsing and
    /// required-field validation are a wiring concern.
    pub top: Option<TopSetting>,
    /// The process-wide TUI keymap (keybindings slice 1): the default keymap with
    /// every top-level `keys { … }` block lowered and merged onto it. Always present
    /// — an absent `keys` block leaves this the stock [`Keymap::default`] — so no
    /// downstream consumer has to know the defaulting rule. Consumed by the TUI's
    /// key dispatch and by its help/footer legends.
    // Kept, not a span: the keymap carries no source line (static action names and
    // parsed chords), but a rebound key IS semantic identity a reload must notice, so
    // it stays in the equality comparison (see `crate::semantic`).
    #[strip_spans(keep)]
    pub keymap: Keymap,
}

/// A parsed top-level `bind { … }` block: the host server's listen settings as an
/// opaque [`SettingsTree`] and the block's source line (ADR-0060). The body is stored
/// verbatim (const-/env-substituted like every settings block) and never interpreted
/// here — the wiring layer reads `listen`/`password` and validates the address, the
/// same stance a [`Trigger`] or [`Sandbox`] takes toward its settings.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct BindSetting {
    /// The block body, opaque to the core and read by the wiring layer.
    pub settings: SettingsTree,
    /// The block wrote a bare-word `password none` (v1) or the literal `password nil`
    /// (v2): the endpoint deliberately opts out of its shared secret and binds
    /// **unauthenticated** (ADR-0060 §6 amendments). The one key the core peeks at,
    /// because quotedness is load-bearing in v1 — a quoted `password "none"` or an
    /// `@`-reference expanding to `none` leaves this `false` and reads as a literal
    /// password. When set, `settings` carries **no** `password` entry at all, so nothing
    /// downstream can confuse the sentinel with a value.
    #[strip_spans(keep)]
    pub password_none: bool,
    /// Source line of the `bind` keyword (for the duplicate diagnostic).
    #[strip_spans(span)]
    pub line: usize,
}

/// A parsed top-level `top { … }` block: the client's server-endpoint settings as an
/// opaque [`SettingsTree`] and the block's source line (ADR-0060). Stored and treated
/// exactly like a [`BindSetting`] — the wiring layer reads `endpoint`/`password` later.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct TopSetting {
    /// The block body, opaque to the core and read by the wiring layer.
    pub settings: SettingsTree,
    /// Source line of the `top` keyword (for the duplicate diagnostic).
    #[strip_spans(span)]
    pub line: usize,
}

/// A parsed top-level `keys { … }` block: the keybinding overrides as an opaque
/// [`SettingsTree`] and the block's source line (keybindings slice 1). Stored
/// **opaquely**, exactly like a [`BindSetting`] — the vendor-blind settings grammar
/// carries the block body verbatim, and [`crate::keymap::lower_keymap`] interprets it
/// (resolving scopes/actions/chords and validating collisions) at `validate` time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeysSetting {
    /// The block body, opaque to the grammar and interpreted by the keymap lowering.
    pub settings: SettingsTree,
    /// Source line of the `keys` keyword.
    pub line: usize,
}

/// A parsed top-level `runs_dir` directive: the raw path as written and its
/// source line. The path is stored verbatim (bare or quoted) and const-substituted
/// (`@{HOME}`) by the post-merge pass, exactly like a service `work_dir`; the app
/// resolves it to each service's run-tree anchor.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct RunsDirSetting {
    /// The run-root path exactly as written (post-substitution once lowered).
    #[strip_spans(keep)]
    pub value: String,
    /// Source line of the directive (for the duplicate diagnostic).
    #[strip_spans(span)]
    pub line: usize,
}

/// A proc (lang-v2 §8), lowered: its identity and its code.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Workflow {
    /// The workflow's unique top-level name.
    #[strip_spans(keep)]
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Recorded, not yet resolved.
    // Kept, not a span: a pure function of the kept `name` — identity, like it (ADR-0072 §1).
    #[strip_spans(keep)]
    pub namespace: String,
    /// Source line of the definition header (for diagnostics).
    #[strip_spans(span)]
    pub line: usize,
    /// The proc's code: its parameters, file, line and statements. Shared behind an
    /// `Arc` because it is cloned with every model clone (a reload diff, an instance copy)
    /// and is never mutated after lowering.
    pub code: Arc<afkd_lang::ir::Code>,
}

/// Which per-service lifecycle verb a `daemon.*` service action sends (ADR-0052 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleAction {
    /// `afkd_start` — re-arm a stopped service (a no-op if it is running).
    Start,
    /// `afkd_stop` — drain, clean up, and park a running service.
    Stop,
    /// `afkd_restart` — stop a service and re-arm it on the `Stopped` edge.
    Restart,
    /// `afkd_trigger` — force one run of a service, exactly as the `[t]` key does.
    Trigger,
}

impl LifecycleAction {
    /// The verb's keyword spelling — the **single source** of the four strings, so
    /// the narration and the fault messages cannot drift apart.
    pub fn keyword(&self) -> &'static str {
        match self {
            LifecycleAction::Start => "afkd_start",
            LifecycleAction::Stop => "afkd_stop",
            LifecycleAction::Restart => "afkd_restart",
            LifecycleAction::Trigger => "afkd_trigger",
        }
    }
}

/// One environment binding inside an `env { … }` baseline or an `in_env { … }`
/// scope (ADR-0023): a name and its literal value.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct EnvBinding {
    /// The environment variable name (e.g. `TOKEN`).
    #[strip_spans(keep)]
    pub name: String,
    /// The binding's literal value, written in the config and used verbatim (no
    /// interpolation).
    #[strip_spans(keep)]
    pub value: String,
    /// Source line of the binding (for the duplicate/format diagnostic), mirroring
    /// the per-construct line idiom.
    #[strip_spans(span)]
    pub line: usize,
}

/// The default service icon when none is written — 🔹 (U+1F539), a single codepoint
/// that is inherently emoji (no VS16) and unambiguously 2 cells. Mirrored as
/// `DEFAULT_ICON` in the tui layout (no shared low-level crate makes one worth a
/// dependency; the group 📜/📦 glyphs are likewise duplicated as literals).
pub(crate) const DEFAULT_ICON: &str = "🔹";

/// A service: a working location, a [`Trigger`], and a lifecycle trio of code
/// slots — `init` (once at start), `on_trigger` (each run), `cleanup` (once at
/// stop) (ADR-0012 §2). A service with only `on_trigger` is exactly today's
/// service; `init`/`cleanup` default to none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The service's unique top-level name.
    pub name: String,
    /// Source line of the definition header (for diagnostics).
    pub line: usize,
    /// Working location; defaults to the current directory (`.`). Declared with the
    /// preferred key `work_dir` (deprecated alias: `root`, which still loads with a
    /// warning). The field name is unchanged — both spellings lower to it.
    pub root: PathBuf,
    /// The single trigger that runs this service.
    pub trigger: Trigger,
    /// Whether this service is **armed and running at process boot** (ADR-0043).
    /// **Initial-state-only**: it governs boot arming, not a runtime toggle — `true`
    /// (the default, and the value of an absent key) arms the service Running exactly
    /// as today, while `false` seeds it in the parked `Stopped` state with its trigger
    /// un-armed (so `init` does not run at boot). A manual `Start` (ADR-0026) always
    /// arms regardless, so the flag is consulted only once, at boot.
    ///
    /// Note: `autostart` is a newly added public `Service` field
    /// (ADR-0043). It defaults to `true` — a service with no `autostart` key is
    /// byte-for-byte today's service — following the per-field additive idiom of
    /// `init`/`cleanup`.
    pub autostart: bool,
    /// Whether a **successful** keyless run keeps its `runs/<service>/<run-id>/` run
    /// dir. `true` (the default, and the value of an absent key) persists every run
    /// exactly as today; `false` deletes a successful run's own run dir at teardown
    /// while keeping a **faulted** one for debugging.
    ///
    /// Unlike [`Self::autostart`], this is **not** initial-state-only: a running
    /// instance reads it on every run, so a reload that flips it is a real
    /// definition change (it is semantic, and marks the running service stale so the
    /// next run honours the new value).
    ///
    /// Note: `persist_runs` is a newly added public `Service` field.
    /// It defaults to `true` — a service with no `persist_runs` key is byte-for-byte
    /// today's service — following the per-field additive idiom of `init`/`cleanup`.
    pub persist_runs: bool,
    /// Whether the **first** faulted run of `run` stops the service. `false` (the
    /// default, and the value of an absent key) runs on regardless, exactly as
    /// today; `true` parks the service `Stopped` after one fault, by the same route
    /// `afkd_stop self` takes — the in-flight body finishes, `cleanup` runs, and the
    /// entry is re-armable with `s`.
    ///
    /// Scoped to the `run` body: `init` keeps its hardwired crash gate (ADR-0012 §5)
    /// and a `cleanup` fault stays best-effort/logged.
    ///
    /// Like [`Self::persist_runs`] and unlike [`Self::autostart`], this is **not**
    /// initial-state-only: it is baked into the retained runner, so a reload that
    /// flips it is a real definition change that marks the running service stale.
    ///
    /// Note: `stop_on_error` is a newly added public `Service` field.
    /// It defaults to `false` — a service with no `stop_on_error` key is
    /// byte-for-byte today's service — following the per-field additive idiom of
    /// `init`/`cleanup`.
    pub stop_on_error: bool,
    /// The service-level environment baseline (ADR-0023): bindings merged onto
    /// every spawn this service makes, beneath any enclosing `in_env` scope. Empty
    /// by default — a service with no `env` block is byte-for-byte today's service.
    pub env: Vec<EnvBinding>,
    /// The whole-service confinement policy declared by `sandbox NAME`, or `None`
    /// when the service names none (ADR-0015 §2). **Pure sugar**: a `Some(name)`
    /// confines `init`, `run`, and `cleanup` alike by wrapping each body in an
    /// *outermost* `in_sandbox NAME` at construction (the app layer), so at runtime
    /// there is still only the `in_sandbox` mechanism — the property composes via
    /// the meet with any inner `in_sandbox` and never widens or overrides it. The
    /// name resolves against a top-level `sandbox NAME { … }`; an unknown name is a
    /// load-time [`ConfigError::UnknownSandbox`](crate::ConfigError), the same fault
    /// class as an `in_sandbox` step.
    ///
    /// Note: `sandbox` is a newly added public `Service` field. It
    /// defaults to `None` — a service with no `sandbox` key is byte-for-byte today's
    /// service — following the per-field additive idiom of `init`/`cleanup`/
    /// `autostart`. ADR-0015 §3 removed the property from every level; this re-adds
    /// it at the **service level only**, as strict sugar over `in_sandbox` (see the
    /// ADR-0015 amendment note).
    pub sandbox: Option<String>,
    /// The cross-service mutual-exclusion lane declared by `queue NAME { priority … }`,
    /// or `None` when the service names none. A `Some(_)` serializes the service's
    /// **runs** — every run of `run` — against every other service on the same lane: at
    /// most the lane's declared parallelism (1 unless the declaration says otherwise) hold
    /// it at once, and a run that comes due on a full lane waits for it.
    /// `init`/`cleanup` are not on the lane, so a service on a busy lane still arms at
    /// once and a restart never waits for it. The name resolves against a top-level
    /// `queue NAME`; an unknown name is a load-time
    /// [`ConfigError::UnknownQueue`](crate::ConfigError).
    ///
    /// The [`QueuePriority`] rides here rather than on the lane because it is the
    /// *service's place on that lane* (see [`QueueRef`]): when the lane frees it goes to
    /// the waiting run with the highest level, ties broken by arrival order, so
    /// equal-level lane-mates keep the plain arrival order they have always had. Nothing
    /// is preempted — priority decides who goes next, never who is interrupted — and a
    /// `Low` service behind an always-ready `High` one can wait indefinitely.
    ///
    /// The name is stored **resolved** (see [`QueueRef::name`]); `sandbox` above stores
    /// its reference as written and resolves it again at run time, which the queue
    /// deliberately does not copy.
    pub queue: Option<QueueRef>,
    /// The body run **once at service start**, before the trigger arms and before
    /// any run is possible (ADR-0012 §2/§5). `None` when the slot is not written or
    /// holds no statements — a service with no `init` is exactly today's service.
    ///
    /// The supervisor runs it before the drive loop and gates the loop on its
    /// success (`engine`'s `run_service_lifecycle`, ADR-0012 Slice B).
    pub init: Option<Arc<afkd_lang::ir::Code>>,
    /// The body run **on each trigger run** — the per-run body. Declared with the
    /// preferred key `run` (deprecated alias: `on_trigger`, which still loads with a
    /// warning; `on_trigger` was itself the earlier rename of `steps`, and `steps`
    /// is now a hard break). The field name is unchanged — both spellings lower to it.
    ///
    /// Note: the field is still named `on_trigger` (the internal name
    /// is kept to minimise blast radius); the preferred *config* key is now `run`
    /// (deprecated aliases: `on_trigger`, and before it `steps`). Its runtime
    /// behavior is unchanged — it is still the body the supervisor interprets on
    /// every run.
    pub on_trigger: Option<Arc<afkd_lang::ir::Code>>,
    /// The body run **once at service stop**, on every exit path (ADR-0012 §2/§5).
    /// `None` by default.
    ///
    /// Contract: `cleanup` **always runs** — on a clean shutdown, a faulted drive
    /// loop, *and* after a partial or failed `init`. Because it must tolerate a
    /// **half-initialized state**, `cleanup` bodies are written defensively: a
    /// `fs.remove_file` that may race an absent target uses `force=true` to no-op
    /// on absence (ADR-0033 §6). A fault inside `cleanup` is best-effort: logged,
    /// but it changes nothing after it (ADR-0012 §5).
    ///
    /// The supervisor runs it on every exit path, including a graceful drain under
    /// the run `StopToken` (`engine`'s `run_service_lifecycle`, ADR-0012 Slices B/C).
    pub cleanup: Option<Arc<afkd_lang::ir::Code>>,
    /// The trigger's **hook slots** a v2 service fills (`on_claim`, `on_done`, `on_park`,
    /// `on_fail`, lang-v2 §13.8), in source order: bodies the trigger runs around a claim
    /// rather than the supervisor around the service. Empty for every v1 service and every
    /// kind that declares none.
    pub hooks: Vec<TriggerHook>,
    /// The dashboard **group** this service renders under: the bucket the collapsible
    /// tree view groups it into. Since ADR-0072 step 6 removed the `group` key, this
    /// **is the service's namespace** — a namespaced `service ops::backup` carries
    /// `ops`, and a bare, non-namespaced service carries the empty string, which the
    /// tree renders at the top level, in no bucket (ADR-0066 peer-row render). No
    /// downstream consumer has to know the derivation: it reads the field.
    ///
    /// It is **part of the service's qualified identity** (`ns::name`), not a span —
    /// re-namespacing a running service is an identity change, so on reload the old
    /// qualified name orphans (🪦, its run-history abandoned) and the new one is added
    /// under its new namespace, rather than the same service marking stale in place
    /// (see [`crate::semantic::StripSpans`]).
    pub group: String,
    /// The service's `afkd top` icon, rendered as `<icon> <name>` in the service cell.
    /// Defaults to 🔹 (U+1F539) when the service names none. Unlike [`Self::group`] this
    /// is **cosmetic, not identity** — a recoloured running service is the same
    /// definition, not a stale one, so [`crate::semantic::StripSpans`] zeroes it.
    pub icon: String,
    /// The service's own sentence — what it exists *for*, rendered as the `About` band at
    /// the top of its `afkd top` info page. Empty when the service names no
    /// `description`, which is the "no band, no row spent" key (the `queue == ""` ⇒ no
    /// `Queue` row convention). Cosmetic, not identity, exactly like [`Self::icon`]:
    /// [`crate::semantic::StripSpans`] zeroes it, so a re-worded service is the same
    /// definition rather than a stale one, and the new wording rides the *reload's* own
    /// wire-metadata diff.
    pub description: String,
    /// The **elastic pool** this service is copy 0 of (`instances auto`), or `None`
    /// for every service today — including a fixed `instances N`, which expands at load
    /// and leaves nothing for runtime to know.
    ///
    /// This is the single deliberate leak of `instances` past validation, and the
    /// ADR-0047 decision #1 amendment `auto` forces: a fixed count is a pure load-time
    /// expansion (decision #1, "nothing downstream knows the word `instances`"), but an
    /// *elastic* pool is minted and retired while the daemon runs, so the app's pool
    /// controller has to be told which service is a pool's copy 0. Nothing else reads it.
    ///
    /// It is **semantic, not a span**: `instances 3 → auto` is a real definition change,
    /// so the running copy 0 marks stale and is adopted by a restart like any other edit.
    pub pool: Option<PoolSpec>,
}

impl Service {
    /// Every body the service carries: `init`, `on_trigger`, `cleanup` and each hook's, in
    /// that order, the slots not written left out — the one walk for what an agent, skill
    /// or sandbox a body names must be built or seen for.
    pub fn bodies(&self) -> impl Iterator<Item = &afkd_lang::ir::Code> {
        [&self.init, &self.on_trigger, &self.cleanup]
            .into_iter()
            .chain(self.hooks.iter().map(|hook| &hook.body))
            .flatten()
            .map(Arc::as_ref)
    }
}

/// The trigger hook slots afkd runs, each at its moment (lang-v2 §13.8): `on_claim` after
/// the plugin claims a unit and before `on_run`, and `on_done`, `on_park` or `on_fail` —
/// the one the run's outcome picks — after the plugin's own `finish`.
pub const HOOK_SLOTS: [&str; 4] = ["on_claim", "on_done", "on_park", "on_fail"];

/// One trigger hook slot a v2 service fills (lang-v2 §13.8): the slot's name, as its
/// plugin's manifest declares it, and its body.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct TriggerHook {
    /// The slot, `on_claim` … `on_fail`.
    #[strip_spans(keep)]
    pub name: String,
    /// The code the trigger runs at the slot's moment; `None` when the slot holds no
    /// statements.
    pub body: Option<Arc<afkd_lang::ir::Code>>,
}

/// How a service's copies are sized (`instances`) — the one shape that survives
/// validation, on [`Service::pool`].
///
/// One variant today: a fixed `instances N` expands into N whole services at load and
/// carries no pool, so only `auto` is representable here. It is an enum rather than a
/// bool so a future spelling (`instances auto 4`, an authored ceiling — explicitly not
/// v1) is an added variant, not a changed field type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolSpec {
    /// `instances auto`: keep exactly one copy idle and warm, growing to
    /// `MAX_INSTANCES` copies while every copy is busy and retiring a copy that has
    /// been idle past the cool-down while another idle copy exists.
    Auto,
}

/// The env var each instance copy carries: its own index, the `<index>` of its
/// `<base>.<index>` name (ADR-0047 decision #5, lang-v2 §12.5). Public because the app's
/// pool controller rewrites exactly this binding when it mints a copy at run time, and
/// must not spell the name a second time.
///
/// Its fixed-count sibling `AFKD_INSTANCE_COUNT` stays private to the expansion: an
/// `instances auto` pool never injects it (a `hash % COUNT` shard cannot be sound over a
/// pool whose size changes), so nothing outside the lowering needs the name.
pub const ENV_INSTANCE: &str = "AFKD_INSTANCE";

/// The inclusive upper bound on a service's `instances` copies (ADR-0047 decision
/// #6), the ceiling of an `instances auto` pool too. Public because the app's pool
/// controller must grow against **this** constant rather than a copy of it.
pub const MAX_INSTANCES: usize = 10;

/// The name of a service's instance copy — the **one** naming rule for `instances`,
/// shared by the load-time expansion of a fixed count and the runtime mint of an `auto`
/// pool, so the two can never drift (ADR-0047 decision #2, as amended by lang-v2 §12.5).
///
/// Every copy, index `0` included, is `<base>.<index>`: `instances 5` gives
/// `bosse.0 … bosse.4`, and an `auto` pool starts at `bosse.0` and grows through the
/// same names. The `.` is the separator lang-v2's qualified identity already uses, so a
/// copy reads as one more segment of its service's name, and [`crate::name_segment`]
/// carries it into the run dir and branch unchanged (`Afkd::Develop.1` →
/// `afkd.develop.1`). A service with `instances 1` is never passed through here: it
/// keeps its bare name.
pub fn instance_name(base: &str, index: usize) -> String {
    format!("{base}.{index}")
}

/// A name split into the base it would be a generated copy of and its index —
/// `Some(("worker", 7))` for `worker.7` — or `None` when the name is not
/// instance-shaped. [`instance_name`]'s inverse, and the **one** parser of the naming
/// rule (ADR-0047 decision #2, lang-v2 §12.5): nothing else splits a copy's name.
///
/// The suffix is read off the **last** `.`, the one [`instance_name`] would have minted,
/// so a base that itself carries one keeps its shape (`a.b.0` ⇒ `a.b`). Only a name a
/// mint could have produced is instance-shaped: the base must be non-empty, and the tail
/// must be the canonical decimal of an index below [`crate::MAX_INSTANCES`]. So
/// `worker.x`, `worker.`, `.0`, `worker.1x`, a non-ASCII digit, a padded `worker.01` and
/// an out-of-range `worker.10` are all ordinary names — which keeps the reserved set
/// validate enforces exactly `<base>.0 … <base>.9`, and no more.
///
/// Public because it serves the **runtime** family rule (ADR-0047 decision #8) and the
/// pool controller as well as validate's name reservation, and works on **full** names —
/// `ops::worker.1` rsplits to `ops::worker` — so no caller splits a namespace first.
pub fn instance_split(name: &str) -> Option<(&str, usize)> {
    let (base, tail) = name.rsplit_once('.')?;
    let index: usize = tail.parse().ok()?;
    let canonical = !base.is_empty() && tail == index.to_string();
    (canonical && index < crate::MAX_INSTANCES).then_some((base, index))
}

/// The base a name would be a generated copy of — `Some("worker")` for `worker.7` — or
/// `None` when the name is not instance-shaped: [`instance_split`] without the index.
pub fn instance_base(name: &str) -> Option<&str> {
    instance_split(name).map(|(base, _)| base)
}

/// Every live member of `base`'s instance family, in index order: `base` itself when
/// it is live (a service with `instances 1`), and each `base.<index>` present in
/// `names` (a fixed `instances N` or an `auto` pool). The bare name alone for every
/// ordinary service.
///
/// The family is defined **lexically** — no caller needs to know the word `instances` —
/// so a fixed count and an elastic `auto` pool read identically, and a member the pool
/// mints a moment later is simply not in the answer (ADR-0047 decision #8).
///
/// A family is anchored on its **copy 0** — the bare `base` or `base.0`: with neither in
/// `names` the answer is empty, even if other copies are present. So an `auto` pool
/// whose only live copy is `develop.0` is still addressed as `develop`, while `develop`
/// never addresses a stray `develop.3` on its own. Validate reserves `<base>.0 …
/// <base>.9` beside every authored name, so a config holds a `develop.0` only as the
/// expansion minted it — except a hand-written `develop.0` with no authored `develop`
/// beside it, the one shape that anchors a family nobody authored (a legal config, as
/// a lone hand-written base was before).
///
/// Sorted by the **parsed** index rather than lexically: at `MAX_INSTANCES` the two agree,
/// but the order must not lean on the cap.
///
/// `base` is matched **folded** ([`crate::fold_name`]) — case is not part of a name's
/// identity, so `afkd::develop` addresses a running `Afkd::Develop.0`. Members are the
/// spellings `names` carried, so the frames a caller mints and the `<service>: <outcome>`
/// lines it prints keep the daemon's own spelling.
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
        .map(|(_, name)| name.to_string())
        .collect()
}

/// A named, reusable confinement policy (ADR-0008 §3) — the fourth top-level
/// definition kind, named and referenced like a `workflow`/`agent`.
///
/// The policy body is a vendor-blind [`SettingsTree`]: the core stores it and
/// **never interprets it**. Its intent keys (`network`, `read_only`,
/// `read_write`) are the *policy-algebra* vocabulary, validated and interpreted by
/// the `afkd-sandbox` crate that composes the policy (ADR-0011 §6) — not here.
/// So this construct names no tool and no policy semantics; it is a generic
/// settings tree under a name.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Sandbox {
    /// The sandbox's unique top-level name (e.g. `repo-only`), referenced by an
    /// `in_sandbox NAME` scoping step (ADR-0015 §2).
    #[strip_spans(keep)]
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Recorded, not yet resolved.
    // Kept, not a span: a pure function of the kept `name` — identity, like it (ADR-0072 §1).
    #[strip_spans(keep)]
    pub namespace: String,
    /// Source line of the definition header (for diagnostics).
    #[strip_spans(span)]
    pub line: usize,
    /// The **actual source file** the sandbox was defined in: per-file line numbers
    /// mean a diagnostic pointing at a sandbox def needs the file to render a usable
    /// `path:line`.
    // A span too: the same policy written in a different file is the same policy. Reset
    // to the empty `PathBuf` (its `Default`).
    #[strip_spans(span)]
    pub file: PathBuf,
    /// The confinement policy, opaque to the core and interpreted by the
    /// backend. Stored, never inspected — the core validates no policy key.
    pub policy: SettingsTree,
    /// The sandbox's **merged order** — a load-time span (mirroring `file`) the const
    /// pass reads so a `@CONST` in the policy can be told from a `const` declared later
    /// in merged order (ADR-0051). `0` at parse, stamped at splice, and zeroed again by
    /// `StripSpans` so it never affects config equality.
    #[strip_spans(span)]
    pub order: usize,
}

/// One installed **companion** plugin a v2 config runs (lang-v2 §16.1), and what its
/// `plugins/@scope/name.afkd` sets (§16.4). The settings are the checked file's values as
/// written, in source order, with no line — so a reload compares a companion by value,
/// and a comment added to its file is not a change. The app fills the manifest's defaults.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Companion {
    /// Its install name, `@scope/name`.
    #[strip_spans(keep)]
    pub install: String,
    /// What its file sets, key by key; empty with no file, or with no config schema.
    #[strip_spans(keep)]
    pub settings: Vec<(String, afkd_lang::ir::SettingValue)>,
}

/// A `plugin NAME { … }` block: the settings one installed **companion** plugin is
/// configured with (ADR-0082 §1) — a top-level directive, not a definition kind.
///
/// A companion is a program the daemon runs alongside itself for as long as it runs
/// (a web UI on a port, a notifier), so — like everything else afkd runs — it is
/// configured from the `.conf`. The body is a vendor-blind [`SettingsTree`], stored
/// exactly as a [`Sandbox`]'s policy is: config-core recognises **no** key inside
/// one, because the vocabulary is the plugin's own and is declared in its manifest's
/// `[config]` table. The app layer resolves [`name`](Self::name) against what is
/// installed and validates the body against that vocabulary.
///
/// The name is **opaque to the grammar** — whatever string the plugins tier accepts
/// is what a block may name — so a scoped `@scope/leaf` name needs nothing here: it
/// lexes as one word and is never read as a const reference.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct PluginBlock {
    /// The installed plugin this block configures, verbatim as it was written
    /// (bare or quoted).
    #[strip_spans(keep)]
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. A plugin name holds no `::` in practice — it is a directory name
    /// — but the split is carried like every other definition's so the two can never
    /// disagree.
    // Kept, not a span: a pure function of the kept `name` — identity, like it.
    #[strip_spans(keep)]
    pub namespace: String,
    /// Source line of the `plugin` keyword (for diagnostics).
    #[strip_spans(span)]
    pub line: usize,
    /// The **actual source file** the block was written in, like a [`Sandbox`]'s.
    #[strip_spans(span)]
    pub file: PathBuf,
    /// The settings the companion is configured with, opaque to the core.
    pub settings: SettingsTree,
    /// The block's **merged order** — a load-time span (mirroring `file`) the const
    /// pass reads so a `@CONST` in the body can be told from a `const` declared later
    /// in merged order (ADR-0051).
    #[strip_spans(span)]
    pub order: usize,
}

/// The inclusive upper bound on a lane's parallelism (`capacity`). Public because the
/// engine's slot and the daemon's set clamp against **this** constant rather than a copy
/// of it.
pub const MAX_QUEUE_PARALLELISM: usize = 32;

/// A named cross-service **mutual-exclusion lane** — the fifth top-level definition
/// kind, and the only one whose body is **optional**.
///
/// A queue is a name and a width: at most [`parallelism`](Self::parallelism) runs hold
/// the lane at once — 1 unless the declaration says otherwise — so every run of a joined
/// service's `run` holds the lane for its whole extent and the lane's members overlap only
/// as far as the number allows. A run that comes due on a full lane waits for it, and the
/// lane is granted by [`QueuePriority`] then arrival order; `init`/`cleanup` never take it.
/// The declaration is written `queue NAME` on its own line, or `queue NAME { parallelism N }`
/// when the shared thing takes more than one job at a time. The *level* belongs to the
/// **reference** ([`QueueRef`]) rather than here — a per-lane default would only say
/// "everyone here is important" — while the *width* is a property of the shared thing
/// itself, so it belongs to the declaration.
///
/// The declaration exists so an undefined reference is a load-time fault: a bare
/// `queue "heavey"` with no declaration would silently buy that service a private lane
/// of one, and the exclusion — the whole point of the feature — would quietly stop
/// working. Naming it also puts it through namespace resolution (ADR-0072/0073), so two
/// `include`d fragments that both say `heavy` do not fuse into one lane.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Queue {
    /// The queue's unique top-level name (e.g. `heavy`), referenced by a service's
    /// `queue NAME` property.
    #[strip_spans(keep)]
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Recorded, not yet resolved.
    // Kept, not a span: a pure function of the kept `name` — identity, like it (ADR-0072 §1).
    #[strip_spans(keep)]
    pub namespace: String,
    /// How many runs may hold this lane at once (`queue NAME { parallelism N }`), `1`
    /// when the declaration is bodyless or names no width. Range-checked at validate
    /// against [`crate::MAX_QUEUE_PARALLELISM`]; `0` is a declared **pause** — the lane
    /// grants nothing until it is widened — and the engine's slot writes it verbatim.
    ///
    /// **Kept, not a span**, deliberately: `behaves_the_same` judges a reload span-blind,
    /// so stripping the width would make "widen the lane and reload" a silent no-op
    /// swallowed by the reload's fast path.
    #[strip_spans(keep)]
    pub parallelism: usize,
    /// Source line of the declaration (for diagnostics).
    #[strip_spans(span)]
    pub line: usize,
    /// The **actual source file** the queue was declared in, like a [`Sandbox`]'s.
    // A span too: the same lane declared in a different file is the same lane.
    #[strip_spans(span)]
    pub file: PathBuf,
    /// The queue's declaration order — a load-time span (mirroring `file`), zeroed by
    /// `StripSpans` so it never affects config equality.
    #[strip_spans(span)]
    pub order: usize,
}

/// How badly a service wants a lane it shares (`queue NAME { priority … }`).
///
/// Three levels and no more: the lane holds at most **one** waiter per service (a service
/// is one thread with one coalescing pending slot, whatever the lane's parallelism), so a
/// fourth level first pays for itself when four different services on
/// one lane must be strictly ordered against each other — which is a scheduling problem
/// one exclusion lane is not the tool for (split the lane instead). Words rather than
/// numbers, because a rank's direction has to be memorised while this DSL's numeric
/// operands are all counts and durations.
///
/// The comparison is defined on [`rank`](Self::rank), **never** on variant order: a
/// numeric spelling (`priority 60`) would then be a grammar-only change, and the words
/// keep meaning exactly what they mean today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueuePriority {
    /// Behind everything else waiting; granted only when no lane-mate wants it.
    Low,
    /// The level a bare `queue NAME` carries — byte-for-byte today's behaviour.
    #[default]
    Normal,
    /// Ahead of everything else waiting, however late it arrived.
    High,
}

impl QueuePriority {
    /// The level's numeric rank, the only thing the lane compares waiters on. Spread out
    /// (25/50/75) so a future numeric spelling has room on either side and between.
    pub fn rank(self) -> u8 {
        match self {
            QueuePriority::Low => 25,
            QueuePriority::Normal => 50,
            QueuePriority::High => 75,
        }
    }

    /// The level `word` spells, or `None` when it spells none — the grammar's whole
    /// vocabulary for the `priority` prop, kept here so the words have one home.
    pub fn from_word(word: &str) -> Option<Self> {
        match word {
            "low" => Some(QueuePriority::Low),
            "normal" => Some(QueuePriority::Normal),
            "high" => Some(QueuePriority::High),
            _ => None,
        }
    }

    /// The word this level is spelled with in config — the inverse of [`from_word`],
    /// kept beside it so the vocabulary has one home. What the `afkd top` info view's
    /// `Queue` row suffixes the lane with.
    pub fn word(self) -> &'static str {
        match self {
            QueuePriority::Low => "low",
            QueuePriority::Normal => "normal",
            QueuePriority::High => "high",
        }
    }
}

impl Ord for QueuePriority {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for QueuePriority {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A service's **place on a lane**: the queue it joined and how badly it wants it.
///
/// The pair is one value because neither half means anything alone — a lane whose every
/// member carries one level says nothing, and a service on no lane has no priority to
/// have. Written `queue NAME { priority high }`, with a bare `queue NAME` carrying
/// [`QueuePriority::Normal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRef {
    /// The lane's name, stored **resolved**: `validate` keeps the canonical qualified
    /// name the namespace walk computed (ADR-0072/0073), so a bare cross-namespace
    /// reference and its qualified spelling are the same string here — and therefore the
    /// same lane at run time, where the app keys its slot registry on this literal.
    pub name: String,
    /// The level this service waits at. Only waiters on the **same** lane are compared:
    /// `High` on `heavy` means nothing to a service on `light`.
    pub priority: QueuePriority,
}

/// A generic, vendor-blind trigger shell (ADR-0006 §5).
///
/// The core carries only a `kind` string to route by and an opaque
/// [`SettingsTree`] the trigger provider interprets; the wiring layer maps the
/// `kind` to a provider (an unknown kind is a wiring error, not a parse error)
/// and the provider validates the settings at construction.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct Trigger {
    /// The trigger kind, e.g. `"interval"`; the wiring layer maps it to a provider.
    #[strip_spans(keep)]
    pub kind: String,
    /// Source line the trigger appears on (for diagnostics).
    #[strip_spans(span)]
    pub line: usize,
    /// The trigger's settings, opaque to the core and interpreted by the
    /// trigger provider.
    pub settings: SettingsTree,
}

/// A generic, vendor-blind agent shell (ADR-0006 §5).
///
/// The core owns only what is genuinely generic: the agent's name, the launcher
/// kind to route by, the core-guaranteed deadline, and an opaque [`SettingsTree`]
/// the worker provider interprets. `timeout` is a typed, core-guaranteed field
/// (the engine enforces it on every worker) and is deliberately **not** in
/// `settings`; neither is `worker_kind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    /// The agent's unique top-level name.
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Recorded, not yet resolved.
    pub namespace: String,
    /// Source line of the definition header (for diagnostics).
    pub line: usize,
    /// Launcher kind, from `worker <kind>`; empty when unset (the app supplies
    /// the default later, so the core stores no vendor token).
    pub worker_kind: String,
    /// Core-guaranteed maximum running time; defaults to one hour. Typed, not a
    /// setting — the engine races every worker run against it.
    pub timeout: Duration,
    /// The named skills this agent draws on (ADR-0017 §3): a vendor-blind list of
    /// skill names (each a relative path, single-segment or namespaced like
    /// `code/review`), pulled out of the opaque `worker { skills … }` block into a
    /// typed core field — exactly as `timeout` is — so the engine can resolve,
    /// link, and grant them without inspecting vendor keys. Empty when the agent
    /// names none. The resolve → link → grant step (the engine) acts on this; the
    /// worker provider never sees it.
    ///
    /// Note: `skills` is a newly added public `Agent` field
    /// (ADR-0017 §3), mirroring the typed `timeout` field.
    pub skills: Vec<String>,
    /// The agent's remaining settings (e.g. `model`, `effort`), opaque to the core
    /// and interpreted by the worker provider. Excludes `worker`, `timeout`, and
    /// `skills` (all typed core facts, ADR-0017 §3).
    pub settings: SettingsTree,
    /// A v2 plugin agent's own settings as the checker typed them, key by key in source
    /// order, with no line — what its worker sends the plugin as JSON, as a
    /// [`Companion`]'s settings are. Excludes `timeout` and `skills`; empty for a
    /// compiled-in kind and every v1 agent.
    pub plugin_settings: Vec<(String, afkd_lang::ir::SettingValue)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_priority_orders_on_its_rank_and_defaults_to_normal() {
        // The ranks are the contract, not the variant order: the lane compares waiters
        // on `rank()`, so a numeric spelling (`priority 60`) later slots between two
        // words without moving either. Pinned as values so a re-spacing is a deliberate
        // edit.
        assert_eq!(
            (
                QueuePriority::Low.rank(),
                QueuePriority::Normal.rank(),
                QueuePriority::High.rank()
            ),
            (25, 50, 75)
        );
        assert!(QueuePriority::Low < QueuePriority::Normal);
        assert!(QueuePriority::Normal < QueuePriority::High);
        // A bare `queue NAME` buys this one — the whole compatibility claim.
        assert_eq!(QueuePriority::default(), QueuePriority::Normal);

        // The words are exactly three, matched whole and case-sensitively like every
        // other closed vocabulary in this DSL.
        for (word, level) in [
            ("low", Some(QueuePriority::Low)),
            ("normal", Some(QueuePriority::Normal)),
            ("high", Some(QueuePriority::High)),
            ("medium", None),
            ("HIGH", None),
            ("", None),
            (" low", None),
            ("50", None),
        ] {
            assert_eq!(QueuePriority::from_word(word), level, "`{word}`");
        }

        // `word` is the inverse: every level spells the word it parses from, and the
        // three spellings are pinned as literals so a re-spelling is a deliberate edit
        // rather than a silent one that still round-trips.
        for (level, word) in [
            (QueuePriority::Low, "low"),
            (QueuePriority::Normal, "normal"),
            (QueuePriority::High, "high"),
        ] {
            assert_eq!(level.word(), word, "{level:?}");
            assert_eq!(QueuePriority::from_word(level.word()), Some(level));
        }
    }

    #[test]
    fn instance_base_reads_back_exactly_what_instance_name_mints() {
        // The round trip, over every index a mint really produces — including a base that
        // already carries a `.` (only the **last** one is the suffix), a namespaced and a
        // PascalCase base, and a non-ASCII base, which the DSL's quoted names allow.
        for base in [
            "bosse",
            "ops::bosse",
            "a.b",
            "städare",
            "shard_worker",
            "Afkd::Develop",
        ] {
            for index in 0..crate::MAX_INSTANCES {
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
        assert!(family("bossey", &live).is_empty());
        assert!(family("bosse", &["bosse.1", "bosse.2"]).is_empty());
        assert!(family("nosuch", &live).is_empty());
        assert!(family("bosse", &[]).is_empty());

        // Full names throughout — a namespaced copy rsplits to its full base, and a
        // global `bosse.2` is not `ops::bosse`'s copy.
        let namespaced = ["ops::bosse.0", "ops::bosse.1", "bosse.2", "ops::bosse.x"];
        assert_eq!(
            family("ops::bosse", &namespaced),
            ["ops::bosse.0", "ops::bosse.1"]
        );
        // A base that itself ends in `.<digits>` is only reachable as itself: `a.1` is
        // `a`'s copy, and `a.1.2` is `a.1`'s.
        let nested = ["a", "a.1", "a.1.2"];
        assert_eq!(family("a", &nested), ["a", "a.1"]);
        assert_eq!(family("a.1", &nested), ["a.1", "a.1.2"]);
    }

    /// The base is matched **folded**, so `afkd stop afkd::develop` reaches a running
    /// `Afkd::Develop.0` — and the members come back in the **snapshot's** spellings,
    /// which is what makes the frame the caller mints land on the daemon's byte-exact
    /// lookup.
    #[test]
    fn instance_family_matches_its_base_across_case_and_answers_in_the_live_spelling() {
        let family = |base, names: &[&str]| instance_family(base, names.iter().copied());

        let live = [
            "Afkd::Develop.2",
            "Afkd::Develop.0",
            "Afkd::Develop.1",
            "deploy",
        ];
        for spelling in ["afkd::develop", "Afkd::Develop", "AFKD::DEVELOP"] {
            assert_eq!(
                family(spelling, &live),
                ["Afkd::Develop.0", "Afkd::Develop.1", "Afkd::Develop.2"],
                "addressed as `{spelling}`"
            );
        }
        // A non-ASCII name folds too, and a near-miss still misses.
        let wide = ["MÜNCHEN::Bereitstellung.0", "MÜNCHEN::Bereitstellung.1"];
        assert_eq!(
            family("münchen::bereitstellung", &wide),
            ["MÜNCHEN::Bereitstellung.0", "MÜNCHEN::Bereitstellung.1"]
        );
        assert!(family("munchen::bereitstellung", &wide).is_empty());
        // The suffix is ASCII digits and is not part of the fold's business: copies with
        // no copy 0 live are still no family.
        assert!(family("afkd::develop", &["Afkd::Develop.1"]).is_empty());
    }
}
