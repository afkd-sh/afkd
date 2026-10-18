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
use crate::settings::{deep_merge, SettingsTree, SettingsValue};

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

/// A named, ordered procedure made of [`Step`]s.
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
    /// The ordered steps that make up the workflow body.
    pub steps: Vec<Step>,
}

/// The condition of a [`Step::If`]: a boolean expression over command steps
/// (ADR-0053 §2).
///
/// Precedence, as the grammar encodes it, is `not` > `&&` > `||`, with parens
/// overriding; parens leave no trace in the tree. `And`/`Or` **short-circuit** at
/// eval time, so a side-effecting leaf on the right runs only when the left leaves
/// the outcome undecided (ADR-0053 §6).
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub enum Guard {
    /// A single command step evaluated for truthiness (ADR-0033 §2): `Proceed` ⇒
    /// true, `Fault`/`Break` ⇒ false. Boxed because a [`Step::If`] holds a `Guard`.
    Cmd(Box<Step>),
    /// `not <guard>` — inverts its operand.
    Not(Box<Guard>),
    /// `<lhs> && <rhs>` — `rhs` is evaluated only when `lhs` holds.
    And(Box<Guard>, Box<Guard>),
    /// `<lhs> || <rhs>` — `rhs` is evaluated only when `lhs` does not hold.
    Or(Box<Guard>, Box<Guard>),
}

/// One step in a workflow or service body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Invoke a named agent with per-call overrides (ADR-0007 §4).
    RunAgent {
        /// Name of the agent to invoke. Resolved against the defined agents by the
        /// `validate` pass; an unknown name is a load-time fault.
        name: String,
        /// The per-call overrides applied to the agent's definition for this one
        /// invocation: the call-site prompt plus any `timeout`/`worker { … }`
        /// retuning. An invocation with no override block carries
        /// [`AgentOverride::default`] (an empty prompt and no retuning).
        over: AgentOverride,
    },
    /// Invoke another workflow as a sub-procedure.
    RunWorkflow {
        /// Name of the workflow to invoke. Resolved against the defined workflows by
        /// the `validate` pass; an unknown name is a load-time fault.
        name: String,
    },
    /// Run a shell command.
    RunCmd {
        /// The command line to run.
        cmd: String,
        /// An opt-in per-command deadline; `None` ⇒ no deadline (today's
        /// behaviour). On expiry the command's process group is torn down through
        /// the same escalation ladder an agent deadline drives (ADR-0037).
        timeout: Option<Duration>,
        /// Launch-and-return bit (ADR-0040): `true` ⇒ spawn the command as a
        /// detached background child and proceed without waiting for it; default
        /// `false` ⇒ today's awaited behaviour. Mutually exclusive with `timeout`
        /// (a detached step never waits, so a deadline could never fire), rejected
        /// at load time. Follows the additive-field idiom of `timeout`.
        detached: bool,
    },
    /// Succeed iff the named path exists, whatever kind it is.
    PathExists {
        /// Path tested for existence.
        path: String,
    },
    /// Succeed iff the named path exists **and** is a regular file.
    IsFile {
        /// Path tested.
        path: String,
    },
    /// Succeed iff the named path exists **and** is a directory.
    IsDir {
        /// Path tested.
        path: String,
    },
    /// Delete the named file (ADR-0033 §6). A command step: bare it faults when
    /// the target is absent, is not a file, or removal fails; `{ force true }`
    /// restores the best-effort no-op-on-absent reading.
    DeleteFile {
        /// Path to delete.
        path: String,
        /// The command's prop bag (ADR-0033 §2): a validated [`SettingsTree`]
        /// carrying `force`. Empty when no bag was written. The engine reads
        /// `force` at runtime via [`SettingsTree::bool`](crate::SettingsTree::bool).
        props: SettingsTree,
    },
    /// Remove the named directory (ADR-0033 §6). Bare = `rmdir` (faults on absent,
    /// non-empty, or not-a-dir); `recurse true` removes a non-empty tree; `force
    /// true` makes a missing target a no-op.
    DeleteDir {
        /// Path to remove.
        path: String,
        /// The command's prop bag: a validated [`SettingsTree`] carrying
        /// `recurse`/`force`. Empty when no bag was written.
        props: SettingsTree,
    },
    /// Create the named directory (ADR-0033 §6). Bare = plain `mkdir` (faults if a
    /// parent is missing or `p` already exists); `create_parents true` = `mkdir -p`
    /// (creates missing parents and is idempotent over an existing **directory**).
    CreateDir {
        /// Path to create.
        path: String,
        /// The command's prop bag: a validated [`SettingsTree`] carrying
        /// `create_parents`. Empty when no bag was written.
        props: SettingsTree,
    },
    /// Dispatch one command to an installed plugin (ADR-0082, amending §3).
    ///
    /// The **only** plugin-dispatch step, and afkd's own keyword: the grammar
    /// stays closed and vendor-blind (ADR-0006 §6), so a config naming a plugin
    /// that is not installed still parses identically on every host and faults at
    /// load/wire time instead. A member of the command steps (ADR-0033 §2), so it
    /// is fallible and may stand as an `if` guard (ADR-0038).
    RunPlugin {
        /// Name of the plugin to dispatch to, flat or scoped (ADR-0082 §9).
        /// Resolved against the installed plugins by the wiring layer; an
        /// uninstalled name is a load-time fault.
        name: String,
        /// The verb to invoke, one of those the plugin's manifest declares.
        /// Resolved with `name`; an undeclared verb is a load-time fault.
        verb: String,
        /// The command's prop bag, lowered to the plugin's `args`. Unlike the
        /// boolean bags of the filesystem verbs its vocabulary lives in the
        /// plugin's manifest, so it is a generic settings tree validated at load
        /// time against the verb's declaration. Empty when no bag was written.
        props: SettingsTree,
        /// Source line of the `run_plugin` keyword. Carried because the load-time
        /// faults for an unknown plugin or verb must point at the step itself —
        /// the enclosing definition's line would send the operator to the wrong
        /// place in a long body.
        line: usize,
    },
    /// Break out of the enclosing [`Step::Repeat`].
    ///
    /// Carries its source line purely for one load-time diagnostic: a `break`
    /// that would escape past an enclosing `in_parallel` boundary is rejected at
    /// load time with this line (ADR-0009 §5/§11). The line plays no part in
    /// execution and is excluded from the variant's interpreter handling.
    ///
    /// Note: the `line` field is newly added to `Step::Break`. It
    /// is the minimal line-tracking the §5 break-in-parallel diagnostic needs,
    /// following the codebase's existing per-construct line idiom (`Workflow`,
    /// `Trigger`, `Agent`, … all carry a source `line`).
    Break {
        /// Source line of the `break` keyword (for the §5 diagnostic only).
        line: usize,
    },
    /// Quit the whole afkd daemon: drain every service and exit 0
    /// (ADR-0049 §3, renamed by ADR-0052 §2, semantics amended). A **nullary
    /// keyword step** modelled on [`Step::Break`]: `afkd_quit` parses to this
    /// with no operands and no block. It is daemon-wide (unlike the per-service
    /// `RestartSelected` control or the `r` reload key) and unconditional. The
    /// daemon drains and exits cleanly; the process manager (`Restart=always`)
    /// is what relaunches it into the freshly-installed binary.
    ///
    /// `line` is carried purely for the codebase's per-construct line idiom
    /// (like `Break`); it plays no part in execution.
    AfkdQuit {
        /// Source line of the `afkd_quit` keyword (unused at execution).
        line: usize,
    },
    /// Reload the daemon's config in place: re-read + reconcile, keep the process
    /// and every other service's in-flight run alive (ADR-0028). A **nullary
    /// keyword step** modelled on [`Step::AfkdQuit`]: `afkd_reload` parses to this
    /// with no operands and no block. It is daemon-wide (reload is process-global,
    /// no target) and the light, config-only tool — unlike [`Step::AfkdQuit`]'s
    /// full drain-and-bounce, it applies a config-only change without a restart.
    ///
    /// Execution **enqueues** a reload onto the existing coalescing channel (the
    /// one SIGHUP / the wire `reload` feed) and returns without blocking; the main
    /// loop applies it between runs. The in-flight run finishes against the config
    /// it started with — a service reloading the config that defines its own
    /// running workflow would be a reentrancy hazard — and the new config takes
    /// effect on the next run.
    ///
    /// `line` is carried purely for the codebase's per-construct line idiom
    /// (like `AfkdQuit`); it plays no part in execution.
    AfkdReload {
        /// Source line of the `afkd_reload` keyword (unused at execution).
        line: usize,
    },
    /// Set a **queue lane's** width from a running body (ADR-0052 §11):
    /// `afkd_queue <lane> { parallelism <n> }`, echoing the lane's own declaration
    /// syntax so a width reads the same whether it is declared or set. Daemon-wide
    /// like [`Step::AfkdReload`] (a lane is shared by every service on it), not
    /// per-service like [`Step::AfkdLifecycle`].
    ///
    /// The change is **immediate and in-memory**: nothing is written back to the
    /// config, so a restart — or any reload — puts the declared width back. Unlike
    /// the two nullary verbs, which only breadcrumb, this one applies inline and
    /// returns: setting a width takes the slot's own state lock for a `usize` write
    /// and a `notify_all`, and a running body holds a *guard*, not that lock, so a
    /// service on lane `build` narrowing `build` cannot deadlock against itself.
    /// Narrowing never interrupts a run already holding the lane — the lane simply
    /// admits nobody new until it is back under the new width.
    ///
    /// The operand resolves against the declared queues at validate (ADR-0072 §3's
    /// local-first rule, the `queue NAME` property's own path) and the canonical
    /// qualified name is stamped back onto the step, because the app keys its slot
    /// registry on that literal. `parallelism` is **required**: a step has nowhere
    /// to print a number to, so a read form would be meaningless, and a bagless
    /// `afkd_queue build` is a load fault.
    AfkdQueue {
        /// The lane whose width is set — the canonical qualified name after validate.
        queue: String,
        /// The width the lane is set to, range-checked (`0..=MAX_QUEUE_PARALLELISM`)
        /// at validate exactly as a declaration's is — `0` included, which pauses the
        /// lane for the rest of the daemon's life.
        parallelism: usize,
        /// Source line of the `afkd_queue` keyword (for the validate-time diagnostics).
        line: usize,
    },
    /// Drive a service's lifecycle — **and every live copy of it** — from a running
    /// body (ADR-0052 §3): `afkd_start` / `afkd_stop` / `afkd_restart` /
    /// `afkd_trigger`, each taking a `self | <name>` operand and an optional same-line
    /// `{ wait; timeout }` bag. `self` never fans out: it is one copy naming itself.
    ///
    /// One variant carrying an [`action`](LifecycleAction) — not four near-duplicate
    /// variants: the four verbs share grammar, validation, and dispatch, and differ
    /// only in the `ServiceControl` the engine emits (§5). Not to be confused with
    /// the nullary, daemon-wide [`Step::AfkdQuit`] (§2).
    ///
    /// A `Named` operand resolves against the **authored** service names at load
    /// (`validate` rejects an unknown one, §8). A service declaring `instances N`
    /// expands to `foo.0`, `foo.1`, … at the very end of validation (ADR-0047, lang-v2
    /// §12.5), and those suffixed names are ordinary bare `Word`s — writable — but they
    /// name no *authored* service, so an operand naming one is a hard `UnknownService`
    /// fault at load. The **authored** name is addressable, though, and it addresses the
    /// whole family (ADR-0047 #8): `afkd_stop foo` validates against the authored `foo`
    /// and, at run time, reaches every live `foo.<index>`. So the copies stay
    /// un*writable* from config while no longer being un*reached* — and under
    /// `instances auto`, "stopping the pool's copy 0 parks the pool" is no longer
    /// starvation alone: the step parks every copy the pool has minted at that moment,
    /// and copy 0 then mints no more. A consequence of the one-scheme naming rule,
    /// surfaced here.
    AfkdLifecycle {
        /// Which lifecycle verb was written.
        action: LifecycleAction,
        /// The service the verb acts on: the executing one, or a named one.
        target: LifecycleTarget,
        /// Whether the step blocks until the supervisor confirms the action
        /// (ADR-0052 §4); `None` ⇒ apply the target-dependent default: a `Named`
        /// target the step is not itself part of waits, and a target that includes
        /// the executing service does not — `self`, the step's own name written out,
        /// and the **family this copy belongs to** (ADR-0047 #8), where a
        /// wait could only ever observe the running copy's own join. A `self` target
        /// that asks to `wait true` is a validate-time fault, for that reason.
        wait: Option<bool>,
        /// The deadline bounding a blocking `wait` (ADR-0052 §4); `None` ⇒ unbounded.
        /// With no wait to bound — an explicit `wait false`, or a self-ish target,
        /// whose `wait` defaults `false` — a `timeout` is dead config, and `validate`
        /// rejects it.
        timeout: Option<Duration>,
        /// Source line of the verb keyword (for the validate-time diagnostics).
        line: usize,
    },
    /// Cut an isolated working copy from a base revision and run a nested body
    /// (ADR-0015 §3). An **execution-context wrapper** (`in_` prefix, body = a
    /// uniform step list): `in_worktree <rev> { steps }`, where `<rev>` is the
    /// revision the copy is cut from. ADR-0015 renamed this from `worktree … {}`
    /// and dropped the optional `from` keyword; the execution semantics are
    /// unchanged (the backing-store read-write union is a later slice).
    ///
    /// Note: `Step::InWorktree` is the renamed `Step::Worktree`
    /// variant and its `rev` field is the renamed `from` field (ADR-0015 §3).
    InWorktree {
        /// Revision the working copy is cut from (the renamed `from`).
        rev: String,
        /// Steps run inside the isolated working copy.
        body: Vec<Step>,
    },
    /// Apply a named confinement policy to a region of steps (ADR-0015 §2).
    ///
    /// An **execution-context wrapper** (`in_` prefix, body = a uniform step
    /// list), joining `in_parallel` and `in_worktree`: `in_sandbox NAME { steps }`
    /// runs `body` with the policy named `NAME` pushed onto the confinement stack
    /// for the body's dynamic extent. It takes a **named reference only** — the
    /// policy is defined top-level (`sandbox NAME { … }`) and referenced here; an
    /// inline policy block is not allowed at the step. Composition is **lexical
    /// nesting → meet** (ADR-0011): the effective policy at a spawn is the meet of
    /// every enclosing `in_sandbox` scope. There is no per-service/agent/call-site
    /// sandbox slot — confinement is applied only by this wrapper (ADR-0015 §2/§3).
    ///
    /// Note: `Step::InSandbox` is a newly added public `Step`
    /// variant.
    InSandbox {
        /// Name of a top-level [`Sandbox`] policy. Resolved against the defined
        /// sandboxes by the `validate` pass; an unknown name is a load-time fault.
        name: String,
        /// Steps run with the named policy pushed onto the confinement stack.
        body: Vec<Step>,
    },
    /// Run the nested body only when the [`Guard`] expression holds (ADR-0033 §2,
    /// ADR-0039, ADR-0053).
    ///
    /// The guard is a boolean expression over **command steps** (ADR-0038), each
    /// evaluated for truthiness: it runs, and `Proceed` ⇒ true while a
    /// `Fault`/`Break` ⇒ false (no run-fault). `else_body` (from a trailing
    /// `else { … }`) is the branch run when the guard does **not** hold, empty when
    /// there is no `else` (ADR-0039 §2).
    ///
    /// Note: `guard` changed from `Box<Step>` to `Guard` and the
    /// `negate` flag was deleted — a leading `not` is now [`Guard::Not`]
    /// (ADR-0053 §3).
    If {
        /// The boolean expression evaluated as the condition.
        guard: Guard,
        /// Steps run when the guard holds.
        body: Vec<Step>,
        /// Steps run when the guard does not hold; empty when there is no `else`.
        else_body: Vec<Step>,
    },
    /// Repeat the nested body up to `times` passes.
    Repeat {
        /// Maximum number of passes.
        times: u32,
        /// Steps repeated each pass.
        body: Vec<Step>,
    },
    /// Pause the sequence for a bounded, shutdown-interruptible delay
    /// (ADR-0009 §7). A value-only leaf (`sleep 10s`): no block, no options.
    ///
    /// The duration reuses the existing parsed [`Duration`] vocabulary
    /// (`15m`/`30s`/`1h`, as `timeout`/`every` already use), so there is no new
    /// value syntax. The engine waits on it through the `Clock`/`StopToken`
    /// interruptible-wait seam — never `std::thread::sleep` — so a `sleep` never
    /// blocks graceful drain: a stop wakes it instantly and the sequence winds
    /// down (ADR-0009 §7).
    Sleep {
        /// How long to pause; a stop signal ends the wait early.
        dur: Duration,
    },
    /// Run the direct child steps **concurrently**, joining when all finish
    /// (ADR-0009 §2). One keyword, no value, no block options — the same shape
    /// as `worktree`/`repeat`/`if` minus the value, reusing the existing
    /// trailing-`{}` block grammar.
    ///
    /// Each direct child is **one concurrent branch** (§3): a multi-step branch
    /// is expressed by extracting it to a named workflow and invoking it with
    /// `run_workflow`. There is no concurrency cap and no config block on the
    /// keyword.
    ///
    /// The block's outcome is a **fail-fast join** (§4): all branches `Proceed`
    /// ⇒ the block proceeds; the first branch to `Fault` cancels the remaining
    /// branches cooperatively and yields that fault (first fault wins). A `break`
    /// lexically inside a parallel body but not enclosed by a `repeat` *within*
    /// that body is a load-time error (§5/§11), so the interpreter never sees a
    /// `Break` escape a parallel boundary.
    ///
    /// Note: `Step::InParallel` is a newly added public `Step`
    /// variant.
    InParallel {
        /// The direct child steps, each run as one concurrent branch.
        body: Vec<Step>,
    },
    /// Add environment bindings to spawns inside a nested body (ADR-0023).
    ///
    /// An **execution-context wrapper** (`in_` prefix, body = a uniform step
    /// list), joining `in_parallel`/`in_worktree`/`in_sandbox`:
    /// `in_env { <bindings> } { steps }` runs `body` with `bindings` merged on top
    /// of the inherited `extra_env` for the body's dynamic extent. Composition is
    /// **child-wins**: an inner binding shadows an outer one of the same name, and
    /// leaving the body restores the prior environment (pop-on-exit by dropping the
    /// child context). Each binding is a literal `KEY "value"` used verbatim.
    InEnv {
        /// The ordered environment bindings applied to the body's spawns.
        bindings: Vec<EnvBinding>,
        /// Steps run with the bindings merged onto the inherited environment.
        body: Vec<Step>,
    },
    /// Abort the enclosing sequence with an explicit fault (ADR-0039 §2). A
    /// terminal action leaf: it surfaces a `Fault` that propagates like any other,
    /// carrying an optional operator-written reason and its source location for a
    /// legible message. Typically the body of an `if not` guard or an `else` branch.
    ///
    /// Note: `Step::Fail` is a newly added public `Step` variant
    /// (ADR-0039). Its `line`/`file` follow the per-construct source-location idiom
    /// (`Break { line }`); `file` is `None` at parse time and stamped with the
    /// including file's path at splice (the only place file identity is available).
    Fail {
        /// The operator-written reason; `None` for a bare `fail`.
        reason: Option<String>,
        /// Source line of the `fail` keyword (for the fault message).
        line: usize,
        /// Path of the file the `fail` was loaded from; `None` until stamped at
        /// splice, then the including file's path (ADR-0039 §C).
        file: Option<PathBuf>,
    },
    /// A workflow-body `foreach k v… in NAME { <steps> }` (ADR-0061 §4, step
    /// position): the same static clone-and-substitute as the top-level form, but
    /// emitting N inline steps instead of N definitions.
    ///
    /// A **parse-time-only** construct: the v1 loop pass expanded
    /// every `ForEach` away — splicing each entry's substituted body in place — before
    /// the const pass, `validate`, lowering, and the interpreter ever run. So no
    /// downstream consumer observes one; the executor's arm is `unreachable!`. Unlike
    /// the top-level `RawForEach`, it carries no `order` (a step `foreach` lives inside
    /// a definition, which has no merged directive order, so declare-before-use is not
    /// enforced for it — ADR-0061 decision, mirroring order-independent `@{MAP:key}`).
    ForEach {
        /// The loop variables, in header order: the first binds each entry's key, the
        /// rest its value atoms, positionally (ADR-0061 §4).
        vars: Vec<String>,
        /// The name of the map this loop iterates. Undefined at expansion ⇒
        /// `UndefinedForeachMap`.
        map: String,
        /// The step body, cloned and substituted once per matching entry, spliced
        /// inline in place of this node.
        body: Vec<Step>,
        /// Source line of the `foreach` keyword (for the header-level diagnostics).
        line: usize,
    },
    /// A v2 proc body or code slot, checked (lang-v2 §7, §8, §12.3): the resolved
    /// statement tree [`afkd_lang::ir`] builds, run by the engine's v2 evaluator rather
    /// than by the v1 interpreter. [`crate::lower`] puts one as the whole body of a proc's
    /// workflow and of each lowered service slot.
    ///
    /// Shared behind an `Arc` because a body is cloned with every model clone (a reload
    /// diff, an instance copy) and is never mutated after lowering.
    Code {
        /// The code: its parameters, file, line and statements.
        code: Arc<afkd_lang::ir::Code>,
    },
}

/// Which per-service lifecycle verb a [`Step::AfkdLifecycle`] spells (ADR-0052 §3).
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
    /// the parser, the serializer, the step label, and the fault messages cannot
    /// drift apart.
    pub fn keyword(&self) -> &'static str {
        match self {
            LifecycleAction::Start => "afkd_start",
            LifecycleAction::Stop => "afkd_stop",
            LifecycleAction::Restart => "afkd_restart",
            LifecycleAction::Trigger => "afkd_trigger",
        }
    }
}

/// Which service a [`Step::AfkdLifecycle`] acts on (ADR-0052 §3): the one executing
/// the step, or one named outright.
///
/// `self` is a reserved word **only in this operand position** — it lexes as an
/// ordinary bare `Word`, so there is no lexer change — and it selects
/// [`SelfService`](LifecycleTarget::SelfService) whether written bare or quoted (the
/// operand's bare/quoted spellings must agree). A service literally *named* `self` is
/// therefore untargetable by name.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub enum LifecycleTarget {
    /// The `self` operand: the service whose body is executing the step.
    SelfService,
    /// A named service, resolved against the authored names at load time.
    // Span-free: a target is a service name, kept wherever it was written.
    Named(#[strip_spans(keep)] String),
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

/// The prompt handed to a [`Step::RunAgent`].
#[derive(Debug, Clone, Default, PartialEq, Eq, StripSpans)]
pub enum Prompt {
    /// Inline prompt text written directly in the configuration.
    // Span-free: a prompt is text, kept wherever it was written.
    Inline(#[strip_spans(keep)] String),
    /// Prompt text drawn from a named file.
    File(#[strip_spans(keep)] String),
    /// No prompt was given (the default: `prompt` is just an always-supplied
    /// override, ADR-0007 §4).
    #[default]
    Empty,
}

/// The per-call overrides a [`Step::RunAgent`] applies to an agent's definition
/// for one invocation (ADR-0007 §4).
///
/// `run_agent NAME { … }` is "invoke this agent with these per-call overrides".
/// The override block mirrors the agent body's structure (ADR-0007 §4.1): the
/// call-site `prompt`/`prompt_file`, an optional `timeout`, and a **kindless**
/// `worker { … }` prop bag of worker-setting overrides. The worker *kind* is the
/// agent's type and is deliberately absent here — it cannot be changed at the
/// call site (§4.2).
///
/// This type is a plain value and stays vendor-blind: `worker` is just a generic
/// [`SettingsTree`] the core never interprets. Merging it with the definition to
/// form the *effective* settings of a call is [`AgentOverride::effective_settings`]
/// (ADR-0007 §5); the wiring layer validates that effective settings tree through
/// the worker provider at load time (§5.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentOverride {
    /// The call-site prompt. `prompt` was never special — it is the override you
    /// always supply (ADR-0007 §4); [`Prompt::Empty`] when none was written.
    pub prompt: Prompt,
    /// The call-site deadline override, replacing the definition's `timeout` for
    /// this invocation when present (ADR-0007 §5).
    pub timeout: Option<Duration>,
    /// The call-site `skills` override (ADR-0017 §3): the typed skill-name list
    /// pulled out of the override's `worker { skills … }` block, replacing the
    /// definition's `skills` for this invocation when present. `None` means the
    /// override named no `skills` (the definition's list wins); `Some(list)`
    /// **replaces** it (lists replace, never append, ADR-0007 §5) — `Some(vec![])`
    /// is an explicit empty override that clears the list. Typed like `timeout`,
    /// out of the opaque `worker` tree, so the engine reads it without inspecting
    /// vendor keys.
    ///
    /// Note: `skills` is a newly added public `AgentOverride` field
    /// (ADR-0017 §3), mirroring the typed `timeout` override.
    pub skills: Option<Vec<String>>,
    /// The kindless `worker { … }` worker-setting overrides, opaque to the core
    /// and deep-merged onto the definition's settings (ADR-0007 §5). Empty when
    /// no `worker` override block was written.
    pub worker: SettingsTree,
}

impl AgentOverride {
    /// The effective worker settings of this call: the definition's `settings`
    /// deep-merged with this override's `worker` settings (ADR-0007 §5). A key in
    /// the override replaces the definition's for scalars/lists/flags; a block in
    /// both merges recursively; lists replace, never append.
    pub(crate) fn effective_settings(&self, definition: &SettingsTree) -> SettingsTree {
        deep_merge(definition, &self.worker)
    }

    /// The effective deadline of this call: the override's `timeout` when present,
    /// else the definition's (ADR-0007 §5, replace semantics).
    pub(crate) fn effective_timeout(&self, definition: Duration) -> Duration {
        self.timeout.unwrap_or(definition)
    }

    /// The effective skill-name list of this call (ADR-0017 §3): the override's
    /// `skills` when present (replacing the definition's, including an explicit
    /// empty list that clears it), else the definition's — the **replace, not
    /// append** semantics `timeout` already follows (ADR-0007 §5).
    pub(crate) fn effective_skills(&self, definition: &[String]) -> Vec<String> {
        match &self.skills {
            Some(skills) => skills.clone(),
            None => definition.to_vec(),
        }
    }

    /// Whether this override retunes the agent at all (a non-empty `worker` block,
    /// a `timeout`, or a `skills` list). A call that only sets a prompt does
    /// **not** retune, so it reuses the agent's base variant rather than minting a
    /// new one (ADR-0007 §5.1) — the prompt rides the [`Step::RunAgent`], not the
    /// agent.
    pub fn retunes(&self) -> bool {
        self.timeout.is_some() || self.skills.is_some() || !self.worker.is_empty()
    }
}

/// The default service icon when none is written — 🔹 (U+1F539), a single codepoint
/// that is inherently emoji (no VS16) and unambiguously 2 cells. Mirrored as
/// `DEFAULT_ICON` in the tui layout (no shared low-level crate makes one worth a
/// dependency; the group 📜/📦 glyphs are likewise duplicated as literals).
pub(crate) const DEFAULT_ICON: &str = "🔹";

/// A service: a working location, a [`Trigger`], and a lifecycle trio of step
/// bodies — `init` (once at start), `on_trigger` (each run), `cleanup` (once at
/// stop) (ADR-0012 §2). A service with only `on_trigger` is exactly today's
/// service; `init`/`cleanup` default empty.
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
    /// any run is possible (ADR-0012 §2/§5). Empty by default — a service with no
    /// `init` is exactly today's service. Reuses the [`Step`] grammar verbatim (no
    /// new step kind).
    ///
    /// The supervisor runs it before the drive loop and gates the loop on its
    /// success (`engine`'s `run_service_lifecycle`, ADR-0012 Slice B).
    pub init: Vec<Step>,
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
    pub on_trigger: Vec<Step>,
    /// The body run **once at service stop**, on every exit path (ADR-0012 §2/§5).
    /// Empty by default.
    ///
    /// Contract: `cleanup` **always runs** — on a clean shutdown, a faulted drive
    /// loop, *and* after a partial or failed `init`. Because it must tolerate a
    /// **half-initialized state**, `cleanup` bodies are written defensively: a
    /// `delete_file` that may race an absent target uses `{ force true }` to no-op
    /// on absence (ADR-0033 §6). A fault inside `cleanup` is best-effort: logged,
    /// but it changes nothing after it (ADR-0012 §5).
    ///
    /// The supervisor runs it on every exit path, including a graceful drain under
    /// the run `StopToken` (`engine`'s `run_service_lifecycle`, ADR-0012 Slices B/C).
    pub cleanup: Vec<Step>,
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
    /// that order — the one walk for what an agent, skill or sandbox a body names must be
    /// built or seen for.
    pub fn bodies(&self) -> impl Iterator<Item = &[Step]> {
        [&self.init, &self.on_trigger, &self.cleanup]
            .into_iter()
            .map(Vec::as_slice)
            .chain(self.hooks.iter().map(|hook| hook.body.as_slice()))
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
    /// The code the trigger runs at the slot's moment.
    pub body: Vec<Step>,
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

impl Agent {
    /// The **effective agent variant** of one `run_agent` call: this definition
    /// merged with the call-site `over` (ADR-0007 §5/§5.1).
    ///
    /// An override is "sugar for an anonymous, pre-validated agent variant"
    /// (ADR-0007 §5.1): a call that retunes the agent ([`AgentOverride::retunes`])
    /// yields a fresh shell with the effective settings/timeout and a **stable,
    /// content-derived name** ([`variant_name`]), so the wiring layer can register
    /// and validate it up front and the interpreter can select it at run time by
    /// computing the same name. A call that only sets a prompt yields the base
    /// agent unchanged — the prompt rides the step, not the agent.
    ///
    /// The `worker_kind` is always this definition's: an override may not change
    /// it (ADR-0007 §4.2).
    pub fn effective_variant(&self, over: &AgentOverride) -> Agent {
        if !over.retunes() {
            return self.clone();
        }
        let settings = over.effective_settings(&self.settings);
        let timeout = over.effective_timeout(self.timeout);
        let skills = over.effective_skills(&self.skills);
        Agent {
            name: variant_name(&self.name, over),
            // A retuned variant keeps its base agent's namespace.
            namespace: self.namespace.clone(),
            line: self.line,
            worker_kind: self.worker_kind.clone(),
            timeout,
            skills,
            settings,
            plugin_settings: self.plugin_settings.clone(),
        }
    }
}

/// The stable name an effective agent variant is registered and selected under
/// (ADR-0007 §5.1).
///
/// A retuning call-site override resolves to an anonymous agent variant; this
/// derives that variant's name deterministically from the base agent name and the
/// override's *retuning* content (its `timeout` and `worker` settings — never the
/// prompt, which is per-call and does not vary the agent). Computing it the same
/// way in the wiring layer (which registers and validates the variant) and the
/// interpreter (which selects it) means a [`WorkerTask`](crate) need carry only
/// this name — the settings-free task seam of ADR-0006 §5 is preserved.
///
/// The name is `<base>#<hash>`: a `#` cannot occur in a parsed agent name (names
/// are bare-word tokens), so a variant name never collides with a real agent's.
pub fn variant_name(base: &str, over: &AgentOverride) -> String {
    use std::hash::{Hash, Hasher};
    // A non-retuning override shares the base agent's variant (the base name).
    if !over.retunes() {
        return base.to_string();
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    over.timeout.hash(&mut hasher);
    // The typed `skills` override is retuning content (ADR-0017 §3), so it folds
    // into the variant identity beside `timeout` and the opaque `worker` tree —
    // two calls differing only in their skill *list* mint distinct variants. Its
    // **order** is not semantic, though, so it is folded out: the reload's identity
    // (`StripSpans`) sorts the list before comparing it, and the two notions of "the
    // same agent" must not disagree. `None` (inherit) and `Some([])` (clear) stay
    // distinct — sorting happens inside the `Option`, never collapsing it.
    let mut skills = over.skills.clone();
    if let Some(list) = &mut skills {
        list.sort();
    }
    skills.hash(&mut hasher);
    hash_settings(&over.worker, &mut hasher);
    format!("{base}#{:016x}", hasher.finish())
}

/// Fold a settings tree's *content* (keys, values, nested blocks) into a hasher,
/// ignoring source lines so two structurally identical overrides written on
/// different lines map to the same variant.
fn hash_settings(tree: &SettingsTree, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    for entry in tree.entries() {
        entry.key.hash(hasher);
        match &entry.value {
            None => 0u8.hash(hasher),
            Some(SettingsValue::Scalar(s)) => {
                1u8.hash(hasher);
                s.hash(hasher);
            }
            Some(SettingsValue::List(items)) => {
                2u8.hash(hasher);
                items.hash(hasher);
            }
        }
        match &entry.block {
            None => 3u8.hash(hasher),
            Some(block) => {
                4u8.hash(hasher);
                hash_settings(block, hasher);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! The model's pure value helpers (ADR-0007 §5): override merge accessors and
    //! the content-derived [`variant_name`] / [`hash_settings`]. Trees are
    //! assembled directly — the model parses nothing.

    use super::*;
    use crate::settings::{SettingsEntry, SettingsTree, SettingsValue};

    fn scalar_entry(key: &str, v: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 0,
            value: Some(SettingsValue::Scalar(v.into())),
            block: None,
        }
    }

    fn tree(entries: Vec<SettingsEntry>) -> SettingsTree {
        SettingsTree::from_entries(entries)
    }

    /// `effective_settings` deep-merges the override's `worker` onto the
    /// definition's settings: a shared key is replaced, a base-only key kept.
    #[test]
    fn effective_settings_merges_override_over_definition() {
        let def = tree(vec![
            scalar_entry("model", "opus"),
            scalar_entry("effort", "low"),
        ]);
        let over = AgentOverride {
            worker: tree(vec![scalar_entry("effort", "high")]),
            ..Default::default()
        };
        let merged = over.effective_settings(&def);
        assert_eq!(merged.scalar("model").unwrap(), "opus");
        assert_eq!(merged.scalar("effort").unwrap(), "high");
    }

    /// A call site may write a list key on several lines too: `effective_settings`
    /// carries **every** one of the override's occurrences, in source order, so the
    /// vendor reading `list("allowed_tools")` downstream sees both rules. The
    /// definition's own atoms are still replaced wholesale (ADR-0007 §5), and the
    /// reading does not depend on whether the definition declared the key at all.
    #[test]
    fn effective_settings_folds_a_multi_line_override() {
        let over = AgentOverride {
            worker: tree(vec![
                SettingsEntry {
                    key: "allowed_tools".into(),
                    line: 12,
                    value: Some(SettingsValue::List(vec![
                        "Bash(git *)".into(),
                        "Read".into(),
                    ])),
                    block: None,
                },
                scalar_entry("model", "opus"),
                SettingsEntry {
                    key: "allowed_tools".into(),
                    line: 14,
                    value: Some(SettingsValue::Scalar("Edit(src/**)".into())),
                    block: None,
                },
            ]),
            ..Default::default()
        };
        let expected = vec![
            "Bash(git *)".to_string(),
            "Read".to_string(),
            "Edit(src/**)".to_string(),
        ];
        let declared = tree(vec![
            scalar_entry("allowed_tools", "WebFetch"),
            scalar_entry("effort", "high"),
        ]);
        let merged = over.effective_settings(&declared);
        assert_eq!(merged.list("allowed_tools"), expected);
        assert_eq!(merged.scalar("effort").unwrap(), "high");
        // …and the same override over a definition that never named the key.
        let undeclared = tree(vec![scalar_entry("effort", "high")]);
        assert_eq!(
            over.effective_settings(&undeclared).list("allowed_tools"),
            expected
        );
    }

    /// `effective_timeout` is the override's when present, else the definition's.
    #[test]
    fn effective_timeout_prefers_the_override_then_falls_back() {
        let def = Duration::from_secs(3600);
        let with = AgentOverride {
            timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        };
        assert_eq!(with.effective_timeout(def), Duration::from_secs(60));
        let without = AgentOverride::default();
        assert_eq!(without.effective_timeout(def), def);
    }

    /// `retunes` is true iff the override carries a timeout or non-empty worker.
    #[test]
    fn retunes_reflects_timeout_or_worker_presence() {
        assert!(!AgentOverride::default().retunes());
        assert!(AgentOverride {
            timeout: Some(Duration::from_secs(1)),
            ..Default::default()
        }
        .retunes());
        assert!(AgentOverride {
            worker: tree(vec![scalar_entry("model", "opus")]),
            ..Default::default()
        }
        .retunes());
        // A prompt-only override does NOT retune.
        assert!(!AgentOverride {
            prompt: Prompt::Inline("go".into()),
            ..Default::default()
        }
        .retunes());
    }

    fn base_agent() -> Agent {
        Agent {
            name: "coder".into(),
            namespace: String::new(),
            line: 5,
            worker_kind: "test-worker".into(),
            timeout: Duration::from_secs(3600),
            skills: vec!["code/review".into(), "git/commit".into()],
            settings: tree(vec![scalar_entry("model", "opus")]),
            plugin_settings: Vec::new(),
        }
    }

    /// `effective_skills` replaces the definition's list with the override's when
    /// present (lists replace, never append, ADR-0007 §5 / ADR-0017 §3), falling
    /// back to the definition's when the override names none.
    #[test]
    fn effective_skills_replaces_then_falls_back() {
        let definition = vec!["code/review".to_string(), "git/commit".to_string()];
        // Override present ⇒ replaces wholesale (NOT a union).
        let replace = AgentOverride {
            skills: Some(vec!["git/commit".into()]),
            ..Default::default()
        };
        assert_eq!(
            replace.effective_skills(&definition),
            vec!["git/commit".to_string()]
        );
        // An explicit empty override clears the list.
        let clear = AgentOverride {
            skills: Some(vec![]),
            ..Default::default()
        };
        assert!(clear.effective_skills(&definition).is_empty());
        // No override ⇒ the definition's list is kept.
        assert_eq!(
            AgentOverride::default().effective_skills(&definition),
            definition
        );
    }

    /// A `skills` override alone retunes the agent (ADR-0017 §3): the merged
    /// variant carries the replaced list, and the variant name reflects it.
    #[test]
    fn skills_override_retunes_and_replaces_not_appends() {
        let agent = base_agent();
        let over = AgentOverride {
            skills: Some(vec!["git/commit".into()]),
            ..Default::default()
        };
        assert!(over.retunes());
        let variant = agent.effective_variant(&over);
        // Replaced, not appended: just the override's one skill.
        assert_eq!(variant.skills, vec!["git/commit".to_string()]);
        assert!(variant.name.starts_with("coder#"));
        // Two overrides differing only in skills mint distinct variants.
        let other = AgentOverride {
            skills: Some(vec!["code/review".into()]),
            ..Default::default()
        };
        assert_ne!(variant_name("coder", &over), variant_name("coder", &other));
    }

    /// Skill **order** is not part of the variant identity (ADR-0017 §3): the same names
    /// in another order name the same agent, because `StripSpans` sorts the same list
    /// before the reload compares it. Folding order out must not fold anything else out:
    /// a changed list, and `Some([])` against `None`, still mint distinct variants.
    #[test]
    fn variant_name_folds_out_skill_order_but_nothing_else() {
        let skills = |list: Option<Vec<&str>>| AgentOverride {
            skills: list.map(|l| l.into_iter().map(String::from).collect()),
            ..Default::default()
        };
        let name = |over: &AgentOverride| variant_name("coder", over);

        let ab = skills(Some(vec!["code/review", "git/commit"]));
        let ba = skills(Some(vec!["git/commit", "code/review"]));
        assert_eq!(name(&ab), name(&ba), "skill order is not semantic");
        // …and the merged variants agree, since `effective_variant` names them this way.
        let agent = base_agent();
        assert_eq!(
            agent.effective_variant(&ab).name,
            agent.effective_variant(&ba).name
        );

        // Sorted, not ignored: an added skill is a real change.
        let abc = skills(Some(vec!["code/review", "git/commit", "docs/write"]));
        assert_ne!(name(&ab), name(&abc));
        // Duplicates are preserved: `[a, a]` is not `[a]`.
        assert_ne!(
            name(&skills(Some(vec!["code/review", "code/review"]))),
            name(&skills(Some(vec!["code/review"])))
        );
        // Clearing the list is not inheriting it — but a `None` override does not retune
        // at all, so compare it through a retuning sibling field.
        let cleared = AgentOverride {
            skills: Some(vec![]),
            timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        };
        let inherited = AgentOverride {
            skills: None,
            timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        };
        assert_ne!(name(&cleared), name(&inherited));
    }

    /// A non-retuning override yields the base agent unchanged (same name, same
    /// fields) — the prompt rides the step, not the agent (ADR-0007 §5.1).
    #[test]
    fn effective_variant_of_a_prompt_only_override_is_the_base_agent() {
        let agent = base_agent();
        let over = AgentOverride {
            prompt: Prompt::Inline("go".into()),
            ..Default::default()
        };
        let variant = agent.effective_variant(&over);
        assert_eq!(variant, agent);
        assert_eq!(variant.name, "coder");
    }

    /// A retuning override mints a fresh variant: merged settings/timeout, the
    /// definition's worker kind (an override cannot change it), and a stable
    /// `<base>#<hash>` name.
    #[test]
    fn effective_variant_of_a_retuning_override_mints_a_named_variant() {
        let agent = base_agent();
        let over = AgentOverride {
            timeout: Some(Duration::from_secs(60)),
            worker: tree(vec![scalar_entry("effort", "high")]),
            ..Default::default()
        };
        let variant = agent.effective_variant(&over);
        // Worker kind is the definition's; the override cannot change it.
        assert_eq!(variant.worker_kind, "test-worker");
        assert_eq!(variant.timeout, Duration::from_secs(60));
        assert_eq!(variant.settings.scalar("model").unwrap(), "opus");
        assert_eq!(variant.settings.scalar("effort").unwrap(), "high");
        assert!(
            variant.name.starts_with("coder#"),
            "expected a content-derived variant name, got {}",
            variant.name
        );
        // The name matches the standalone variant_name helper.
        assert_eq!(variant.name, variant_name("coder", &over));
    }

    /// `variant_name` is the base name for a non-retuning override, and a stable,
    /// content-derived `<base>#<hash>` otherwise — independent of source lines.
    #[test]
    fn variant_name_is_stable_and_content_derived() {
        // Non-retuning ⇒ the base name verbatim.
        assert_eq!(variant_name("a", &AgentOverride::default()), "a");

        // Two overrides with identical retuning content but different lines hash
        // to the same variant name.
        let over1 = AgentOverride {
            timeout: Some(Duration::from_secs(60)),
            worker: SettingsTree::from_entries(vec![SettingsEntry {
                key: "effort".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("high".into())),
                block: None,
            }]),
            ..Default::default()
        };
        let over2 = AgentOverride {
            timeout: Some(Duration::from_secs(60)),
            worker: SettingsTree::from_entries(vec![SettingsEntry {
                key: "effort".into(),
                line: 99,
                value: Some(SettingsValue::Scalar("high".into())),
                block: None,
            }]),
            ..Default::default()
        };
        assert_eq!(variant_name("a", &over1), variant_name("a", &over2));

        // Different content ⇒ different name.
        let over3 = AgentOverride {
            timeout: Some(Duration::from_secs(120)),
            ..over1.clone()
        };
        assert_ne!(variant_name("a", &over1), variant_name("a", &over3));
    }

    /// `hash_settings` (exercised through `variant_name`) folds every value shape
    /// — flag (None), scalar, list — and nested blocks, so structurally distinct
    /// trees produce distinct variant names.
    #[test]
    fn hash_settings_distinguishes_value_shapes_and_blocks() {
        let flag = AgentOverride {
            worker: tree(vec![SettingsEntry {
                key: "verbose".into(),
                line: 0,
                value: None,
                block: None,
            }]),
            ..Default::default()
        };
        let scalar = AgentOverride {
            worker: tree(vec![scalar_entry("verbose", "on")]),
            ..Default::default()
        };
        let list = AgentOverride {
            worker: tree(vec![SettingsEntry {
                key: "verbose".into(),
                line: 0,
                value: Some(SettingsValue::List(vec!["a".into(), "b".into()])),
                block: None,
            }]),
            ..Default::default()
        };
        let block = AgentOverride {
            worker: tree(vec![SettingsEntry {
                key: "verbose".into(),
                line: 0,
                value: None,
                block: Some(tree(vec![scalar_entry("at", "top")])),
            }]),
            ..Default::default()
        };
        let names: Vec<String> = [&flag, &scalar, &list, &block]
            .iter()
            .map(|o| variant_name("a", o))
            .collect();
        // All four value/block shapes hash to distinct variant names.
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "shapes collided: {names:?}");
    }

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
