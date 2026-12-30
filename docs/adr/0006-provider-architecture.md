# ADR-0006 — Provider architecture: a vendor-agnostic core with pluggable vendors

Status: accepted (Phase 3 — provider redesign); **implemented**. This was a
**design-only** record at authoring — the ADR came first, the implementation later
(`ProviderRegistry::builtin`).

Scope: this ADR is design only. It decides the crate set, the seams, the
generic settings model, the wiring registry, and the naming, so a later session
can execute the refactor in independently gate-able slices. **No implementation
code is changed by this ADR.**

The `Trello` and `claude` names that appear throughout are the vendor names this
ADR isolates.

---

## 1. Context — the problem

Vendor concepts have leaked into the core. This is confirmed by grep:

- **`afkd-config` is the DAG root and must know no vendor**, yet it defines
  `Trigger::Trello`, `TrelloTrigger`, `LifecycleAction`, `ListPosition`,
  `TrelloTrigger::derive_board_id`, the `CLAUDE_CLI` token, and Claude-shaped
  agent fields (`model`/`effort`/`permission_mode`/`max_turns`).
- **`afkd-engine` (the pure runtime) inherits the leak** transitively: the
  interpreter builds a `WorkerTask` out of an `AgentSpec` whose fields are Claude
  flags, and its docs name Trello.
- **`afkd-host` mixes generic system adapters** (command/fs/worktree/clock/
  signals/registry) **with two vendors** (`claude_worker`, `trello_client`,
  `trello_trigger`, the `board` seam).
- **`afkd-app`** hard-codes the vendor set in a `match` over `Trigger::Interval
  | Trigger::Trello` and constructs `ClaudeWorker`/`TrelloClient`/`TrelloTrigger`
  by name.

Goal: the **core (config DSL + generic domain) and the runtime (engine) must not
name any vendor.** Each vendor (Claude worker, Trello board+trigger) becomes a
pluggable **provider**. Adding a new vendor (GitHub/GitLab/Jira/…) must need
**zero change to config or engine** — only a new provider crate and one
registration line in the wiring layer.

Principles applied (from ripgrep, **not its layout**):

- **Thin binary over real libraries.** `rg`'s binary only orchestrates; every
  unit of work is a library crate. afkd's bin stays a shell.
- **One-way acyclic crate DAG, small focused crates.** ripgrep:
  `grep-matcher ← grep-regex/grep-pcre2 ← grep-searcher ← grep-printer ← rg`.
- **A trait seam per pluggable behavior, named by the concept it abstracts.**
  ripgrep's `Matcher` lives in `grep-matcher/lib.rs`, `Sink` in
  `grep-searcher/sink.rs` — never `ports.rs`/`adapters.rs`/`traits.rs`. Two
  back-ends (regex-automata, PCRE2) plug in behind one `Matcher`; multiple
  printers behind one `Sink`. **This is the model for our worker/trigger
  providers.**
- **Selection lives at the top, not in the core.** ripgrep dispatches backends
  with enums/feature flags in the `rg` binary; the libraries never choose. Our
  `kind → provider` registry therefore lives in the wiring crate, never in
  config or engine.
- **Per-crate `thiserror` errors; `anyhow` at the bin top; no `unwrap()` on
  fallible paths outside tests; clippy `-D warnings`, rustfmt, clean
  `cargo doc`.** Unchanged from ADR-0001.

---

## 2. Leakage map

Every `file:symbol` that names a vendor today, and its home after the redesign.
(`afkd-system`, `afkd-claude`, `afkd-trello` are the new crates from §3.)

### Trello in the core

> **Superseded (2026-09-26):** the core ships no tracker; see [ADR-0082's amendment](0082-plugins.md#amendment-2026-09-26-the-core-ships-no-tracker).

| Today | Symbol(s) | Target home |
|---|---|---|
| `config/model.rs` | `Trigger::Trello`, `TrelloTrigger` struct + all fields | `afkd-trello` — validated provider settings parsed from the `Trigger` shell's `settings` tree |
| `config/model.rs` | `TrelloTrigger::derive_board_id` | `afkd-trello` (board-id derivation is Trello URL knowledge) — **supersedes ADR-0004 §4** |
| `config/model.rs` | `LifecycleAction`, `ListPosition` | `afkd-trello` (provider-internal types) |
| `config/model.rs` | `Trigger::kind()` returning `"trello"`/`"interval"` | replaced by a generic `Trigger { kind: String, … }` field |
| `config/grammar.rs` | `TRIGGER_KINDS`, `TRELLO_KEYS`, `LIFECYCLE_ACTIONS`, `parse_trello_trigger`, `parse_interval_trigger`, `parse_action`/`parse_one_action`, `derive_board_id` call | removed; replaced by the generic settings-block parser (§5). `TRELLO_KEYS`-style strictness moves to `afkd-trello` validation; `interval` keys to the interval provider |
| `config/grammar.rs` | `ConfigError::UnknownTriggerKind` raised in the grammar | becomes a **registry** error at wiring time ("no provider for trigger kind") |
| `config/lib.rs` | re-exports `LifecycleAction, ListPosition, TrelloTrigger` | removed |
| `config/tests.rs` | `trello_*` parse/lifecycle tests | move to `afkd-trello` (settings-validation tests); generic settings-tree tests stay in config |
| `host/board.rs` | `BoardClient`, `Card`, `Comment`, `BoardError`, `MockBoard` (uses `config::ListPosition`) | `afkd-trello` — **provider-internal** seam (see §3 note on Board) |
| `host/trello_client.rs` | `TrelloClient`, `TRELLO_BASE`, REST mapping | `afkd-trello::client` |
| `host/trello_trigger.rs` | `TrelloTrigger`, `CLAIM_MARKER`, `ATTEMPT_MARKER`, `TASK_FILE`, `CARD_DIR`, `ENV_*`, claim/resume/lifecycle logic | `afkd-trello::trigger` |
| `app/lib.rs` | `Trigger::Trello` match arm, `trello_service`, `TrelloClient::new`, `TrelloTrigger::new` | `afkd-app` registry (the one deliberately vendor-aware place), via the trigger registry |

### Claude in the core

| Today | Symbol(s) | Target home |
|---|---|---|
| `config/model.rs` | `pub const CLAUDE_CLI = "claude-cli"` | **removed from config.** Default worker kind lives in `afkd-app`, sourced from `afkd_claude::WORKER_KIND` — **supersedes ADR-0004 §7** |
| `config/model.rs` | `AgentSpec.{model, effort, permission_mode}` | into the `Agent` shell's `settings` tree; interpreted+validated by `afkd-claude` |
| `config/model.rs` | `AgentSpec.max_turns` | **removed entirely** (§6) |
| `config/model.rs` | `AgentSpec.{timeout, skills}` | into `settings`; interpreted by the worker provider (open Q-1) |
| `config/model.rs` | `AgentSpec.worker` default `CLAUDE_CLI` | `Agent.worker_kind: String`; default supplied by app, not config |
| `config/grammar.rs` | `AGENT_KEYS`, the typed agent-field parsing | reduced to: recognize `worker`, collect the rest as a generic settings tree |
| `config/lib.rs` | re-export `CLAUDE_CLI` | removed |
| `worker/lib.rs` | `WorkerTask.agent: AgentSpec` (carries Claude fields), `worker:"claude-cli"` test literals | `WorkerTask` carries `agent_name + worker_kind + generic run facts`; no vendor fields |
| `engine/interp.rs` | builds `WorkerTask` from `AgentSpec` Claude fields | builds the generic `WorkerTask` from the `Agent` shell |
| `engine/testutil.rs` | `worker:"claude-cli"` literal | generic test kind (e.g. `"test-worker"`) |
| `engine/trigger.rs` | doc mentions "Trello trigger slots in" | reworded generically ("a provider trigger slots in") |
| `host/claude_worker.rs` | `ClaudeWorker`, `EFFORTS`, `PERMISSION_MODES`, `build_args`, `classify`, `is_turn_limit`, deadline race | `afkd-claude` |

### Generic code mis-housed in `host` (no vendor, but moves for the split)

| Today | Target home |
|---|---|
| `host/{command,fs,worktree,clock,signals,registry}.rs` | `afkd-system` (generic effectful adapters) |
| `host/runner.rs` (`ServiceRunner`, `ScratchPolicy`) | `afkd-system` (the `StepRunner` bridge) |

---

## 3. Decision — target crate set + DAG

### Settled premise

The core represents vendor settings as a **generic settings tree**. The grammar
parses

```
agent NAME {
  timeout <duration>             # optional, core-owned (default 1h)
  worker <kind> { <key> <value>… }   # kind optional; settings nested in its body
}
service NAME { trigger <kind> { <key> <value>… }  steps { … } }
```

into vendor-agnostic shells: an `Agent { name, worker_kind, timeout, settings }`
and a `Trigger { kind, settings }`, where `settings` is a generic
key→(scalar|list|block) tree **the core neither interprets nor validates**. Each
provider parses, validates, and defaults its own settings at construction time,
surfacing bad settings as configuration errors. The agent level is a fixed-key
**core** block (`{ timeout, worker }`), isomorphic to `service`'s `{ root, trigger,
steps }`: cross-cutting fields stay at the agent level and the vendor-specific
settings nest under `worker <kind> { … }`.

### Crates (7) and one-line responsibilities

| Crate | Responsibility |
|---|---|
| **`afkd-config`** | The DSL + the generic domain: lexer, cursor, generic grammar, include resolve, validate, loader, value types (`Config`, `Workflow`, `Service`, `Step`, `Prompt`, `Agent` shell, `Trigger` shell, `SettingsTree`/`SettingsValue`/`SettingsError`), `ConfigError`. **Names no vendor.** DAG root. |
| **`afkd-engine`** | The vendor-agnostic runtime: step interpreter, run context + sugar, control-flow `Signal`, `StopToken`, supervisor + shutdown machine, the built-in `IntervalTrigger`, **and every core seam** (`Worker`, `Trigger`, `StepRunner`, `CommandRunner`, `FileSystem`, `Worktrees`, `Clock`, `SignalSource`, `ProcessGroups`) + `MockWorker`. Defines seams; implements only pure logic. (Absorbs today's `afkd-worker`.) |
| **`afkd-system`** | The generic effectful adapters behind the engine's system seams: `command`, `filesystem`, `worktree` (git), `clock`, `signals` (SIGINT), the process-group `registry`, and the `ServiceRunner` (`StepRunner` impl bridging a trigger to the interpreter). No vendor. |
| **`afkd-claude`** | The Claude **worker provider**: implements `engine::Worker`; parses/validates agent settings → `claude` flags; spawns without a shell in a tracked process group; races the deadline; classifies the JSON envelope. Exposes `WORKER_KIND`. |
| **`afkd-trello`** | The Trello **board+trigger provider**: implements `engine::Trigger`; owns the provider-internal `BoardClient` seam + `TrelloClient` (REST) + `MockBoard`, the claim/resume/attempt/lifecycle logic, `ListPosition`/`LifecycleAction`, settings parsing/validation, and board-id derivation. Exposes `TRIGGER_KIND`. |
| **`afkd-app`** | Wiring / **provider registry**: maps `worker_kind → worker provider` and `trigger_kind → trigger provider`, validates every agent/trigger through its provider (→ `ConfigError`), builds the worker router + one supervised service per service, runs the supervisor. **The only crate that names Claude/Trello.** Keeps `load`/`service_plan`/`plan_run`/`Outcome`. |
| **`afkd` (bin)** | Thin shell: args (`lexopt`), render, exit codes. Depends only on app. Unchanged in spirit (ADR-0001/0003). |

Net change from today's 6 crates: merge `afkd-worker` into engine (−1); split
`afkd-host` into `afkd-system` + `afkd-claude` + `afkd-trello` (+2). Two
provider crates is the deliberate, bounded cost of vendor isolation — not an
explosion: each crate has a single, nameable responsibility, and a third vendor
adds exactly one more provider crate plus one registry line.

### The DAG (one-way, acyclic)

```
                         afkd-config            (root: DSL + generic domain, incl. SettingsTree)
                              ▲
                         afkd-engine            (pure runtime + ALL core seams + MockWorker + IntervalTrigger)
                              ▲
                         afkd-system            (generic effectful adapters + ServiceRunner)
                          ▲        ▲
              afkd-claude        afkd-trello  (providers: each impls one engine seam)
                          ▲        ▲
                         afkd-app               (registry/wiring — the only vendor-aware crate)
                              ▲
                         afkd  (bin)            (thin shell)
```

Arrows = "depends on". Edges in detail:

- `engine → config`; `system → engine`; `claude → engine` **and** `claude →
  system` (it needs the process-group `registry` to spawn into a tracked group
  and run the deadline race — the spawn API names `std::process::Command`, an
  effect the pure engine must not name, so it stays a concrete `system` facility,
  not an engine seam); `trello → engine` (uses only engine seams + `ureq` + std;
  it does not spawn children, so it needs no `system` edge); `app → {config,
  engine, system, claude, trello}`; `bin → app`.

No crate reaches a crate above it; no cycles. Config and engine never learn a
vendor exists.

**Why the Board seam is *not* a core seam (deliberate deviation from the initial
"Worker/Trigger/Board seams in engine" sketch).** `BoardClient`'s vocabulary —
lists, cards, comments, `move_card`, `archive_card`, `complete_card`,
`ListPosition` — *is* task-tracker-vendor vocabulary. Hoisting it into the engine
would re-introduce exactly the kind of vendor concept this ADR removes. It is
instead the Trello provider's **internal** seam (the real-client / `MockBoard`
split that keeps the trigger's claim logic unit-testable with no network). The
**core** seam the supervisor drives is the generic `Trigger`; the board lives
behind it, private to `afkd-trello`. If a second board vendor (Jira, GitHub
Projects) ever appears, *then* promoting a generic task-board seam to a shared
crate is reconsidered (Q-5) — but not pre-emptively.

---

## 4. Decision — the generic settings tree

Lives in `afkd-config` (a new `settings` module). The core stores it and never
interprets it.

```rust
/// An ordered settings block: entries in source order (order can be meaningful,
/// e.g. a lifecycle sequence), each tagged with its source line for diagnostics.
pub struct SettingsTree { entries: Vec<SettingsEntry> }

pub struct SettingsEntry {
    pub key: String,
    pub line: usize,
    pub value: SettingsValue,
}

pub enum SettingsValue {
    Flag,                    // bare key:           `mark_complete`
    Scalar(String),          // key + one value:    `board "https://…"`   `model opus`   `every 1h`
    List(Vec<String>),       // key + comma list:   `skills code/review, git/commit`
    Block(SettingsTree),     // key + nested block: `on_finish { … }`     `move_to "Done" { at top }`
}
```

**Generic grammar** (the only shape the core knows for a settings block):

```
block  := '{' entry* '}'
entry  := KEY (scalar | list)? block?
```

That is: a key, an optional inline scalar **or** comma-list, and an optional
nested block. This is uniform and vendor-blind, yet expressive enough for the
real config:

```
trigger trello {
  board         "https://trello.com/b/…"     # Scalar
  poll_interval 30s                          # Scalar
  on_finish {                                # Block { Flag, Scalar+Block }
    mark_complete                            #   Flag
    move_to "Done" { at top }                #   Scalar+Block
  }
}
agent coder {
  timeout 30m                                # core-owned field, at the agent level
  worker claude {                            # the kind; its settings nest in the body
    model  sonnet                            # Scalar  (into settings)
    skills code/review, git/commit           # List    (into settings)
  }
}
```

`move_to "Done" { at top }` is `key="move_to", Scalar("Done"), Block{ at:
Scalar("top") }` — already the shape the shipped `examples/afkd.conf` uses. The
agent's cross-cutting `timeout` stays at the agent level; the worker's vendor
settings nest under `worker <kind> { … }`, mirroring `trigger <kind> { … }`. The
**only** surface regularization on the trigger side: the un-braced single-action
sugar `on_start move_to …` becomes `on_start { move_to … }` (an `on_*` value is
always a block, one action per line). **Q-2: accepted.**

**Typed accessors for providers** (also in `config::settings`), so a provider
validates ergonomically and points errors at the right line:

```rust
pub struct SettingsError { pub key: String, pub line: usize, pub problem: String }

impl SettingsTree {
    pub fn scalar(&self, key: &str)  -> Result<&str, SettingsError>;
    pub fn opt_scalar(&self, key: &str) -> Option<&str>;
    pub fn u32(&self, key: &str)     -> Result<u32, SettingsError>;
    pub fn duration(&self, key: &str)-> Result<Duration, SettingsError>;
    pub fn list(&self, key: &str)    -> Vec<String>;
    pub fn block(&self, key: &str)   -> Option<&SettingsTree>;
    pub fn flag(&self, key: &str)    -> bool;
    /// Reject any key not in `allowed`, with a "did you mean …?" hint — the
    /// ADR-0004 §3 strictness, relocated from the grammar to provider validation.
    /// Then reject any key written more than once that is not in `repeatable`.
    pub fn reject_unknown(&self, allowed: &[&str], repeatable: &[&str])
        -> Result<(), SettingsError>;
}
```

`config` keeps the existing `suggest::nearest` helper and exposes it through
`reject_unknown`, so providers inherit the same typo diagnostics the grammar had.

A block declares its **cardinality** beside its vocabulary, at that same call: the
scalar accessors are find-first, so without a declaration a repeated single-valued
key (`network none` then `network host`) would be lexed, parsed, kept — and never
read. `repeatable` is the keys the block reads as a *sequence* (through `list`/
`take_list`, plus a lifecycle body where every key is one action); everything else
faults at load, naming the key, the repeated line, and the line that already set it.
The second parameter is compile-forced, so a new provider states its cardinality or
does not build.

---

## 5. Decision — generic core replacements (what stays in config/engine)

**Config (`Agent`/`Trigger` shells replace the typed types):**

```rust
pub struct Agent {                 // was AgentSpec
    pub name: String,
    pub line: usize,
    pub worker_kind: String,       // from the `worker <kind>` block's kind word; empty ⇒ app default
    pub timeout: Duration,         // CORE-GUARANTEED deadline (typed; default 1h); engine enforces
    pub settings: SettingsTree,    // the `worker <kind> { … }` block body — model/effort/permission_mode/skills/… opaque to core (NOT timeout, NOT max_turns)
}

pub struct Trigger {               // was the enum with a Trello variant
    pub kind: String,              // "interval" | "trello" | "github" | …
    pub line: usize,
    pub settings: SettingsTree,
}
```

`Service` keeps `{ name, line, root, trigger: Trigger, steps: Vec<Step> }`.
`service_plan`'s `trigger_kind` reads `svc.trigger.kind` (a field, not a hard-coded
`match`).

The struct fields are unchanged; only their grammar *source* moved. `settings` is
now sourced from the `worker <kind> { … }` block body (not from peer keys of
`worker`), and `worker_kind` from that block's kind word. The agent level is a
**fixed-key core block** (`{ timeout, worker }`): a stray vendor key written at the
agent level is an unknown-property error, exactly as `service` rejects keys outside
`{ root, trigger, steps }`. That the data model needed no edit is the signal the
core/vendor boundary was already in the right place.

**Engine seams stay generic** and gain nothing vendor. The **`Step` kinds are
already vendor-free and stay verbatim**: `RunAgent`, `RunWorkflow`, `RunCmd`,
`FileExists`, `DeleteFile`, `Break`, `Worktree`, `If`, `Repeat` — confirmed by
reading `interp.rs`; none names a vendor. `run_agent`/`run_cmd`/`worktree`/`if`/
`repeat`/`file_exists`/`delete_file`/`break`/`run_workflow` remain core DSL.

**The worker seam goes generic.** `WorkerTask` drops `AgentSpec`:

```rust
pub struct WorkerTask {
    pub agent_name: String,        // names the agent the provider validated at construction
    pub worker_kind: String,       // routes to the provider
    pub prompt: String,
    pub working_dir: PathBuf,
    pub run_token: String,
    pub extra_env: BTreeMap<String, String>,
    pub granted_dirs: Vec<PathBuf>,
}
pub enum RunOutcome { Finished, Unfinished, NoReply, CutShort }   // doc generalized: provider-signalled
pub trait Worker { fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError>; }
```

The interpreter, on `RunAgent { name, prompt }`, looks the agent up in the
generic `&[Agent]` shells (unknown ⇒ fault, as today), reads `worker_kind`,
resolves the prompt, and hands the generic `WorkerTask` to the `Worker` seam. **It
never sees a Claude flag.** Vendor settings travelled to the provider at
construction, not through the task.

---

## 6. Decision — the provider registry (wiring), and validation → config errors

Lives in `afkd-app` (never in core). It is the `kind → provider` map and the
one vendor-aware composition root.

```rust
// app — the registry the binary builds once.
pub const DEFAULT_WORKER_KIND: &str = afkd_claude::WORKER_KIND;   // "claude", chosen here

// Worker providers: given the agents of a kind, validate each and return a Worker.
type WorkerFactory = fn(&[&Agent], &Arc<Registry>) -> Result<Box<dyn Worker + Send + Sync>, ConfigError>;
// Trigger providers: given a trigger's settings + service context, return a Trigger.
type TriggerFactory = fn(&SettingsTree, &ServiceCtx, &Arc<Registry>)
        -> Result<Box<dyn Trigger + Send>, ConfigError>;
```

Wiring flow (`app::run`):

1. Group every `Agent` by `worker_kind` (empty ⇒ `DEFAULT_WORKER_KIND`). For each
   kind, look up the worker factory; **unknown kind ⇒ `ConfigError`**. The factory
   (e.g. `afkd_claude`) validates each agent's `settings` (`reject_unknown`,
   typed reads, default application) — **any bad setting ⇒ `ConfigError`** —
   stores the typed per-agent config by name, and returns a boxed `Worker`.
2. Build a generic **worker router** (`Box<dyn Worker>` holding `kind → Box<dyn
   Worker>`) that dispatches `task.worker_kind` to the right provider. The router
   is vendor-blind and lives in app (it is part of the registry).
3. For each `Service`, look up the trigger factory by `service.trigger.kind`;
   **unknown kind ⇒ `ConfigError`**. The factory validates `trigger.settings` and
   returns a boxed `Trigger`. `interval` is registered too, pointing at
   `engine::IntervalTrigger` (so even the built-in is uniform — no special case in
   the wiring loop).
4. Assemble `SupervisedService { trigger, runner: ServiceRunner(router, …), clock
   }` and run the `Supervisor` (unchanged).

**Validation → user-facing errors.** Providers return `SettingsError`
(`{key, line, problem}`); the app maps it into a new
`ConfigError::InvalidSetting { kind, key, line, problem }` variant. Because the
binary already downcasts `ConfigError` to render the structured "Could not load
configuration" banner (ADR-0001/0002), bad vendor settings get the *same* good
diagnostics as a syntax error — including the source line — and surface **before**
any service runs. (`render.rs` gains one banner arm for the new variant.)

**Adding a vendor = a new provider crate + one registration line** in app, plus a
dependency edge. Config, engine, and every other provider are untouched.

---

## 7. Decision — remove `max_turns` from the agent surface

`claude` 2.1.168 has **no `--max-turns` flag** (verified in ADR-0005 OQ1);
`build_args` already never passes it — it is a no-op today. In the new model it
would be a Claude-provider setting; since the provider cannot honor it, the
provider **does not list it among its accepted keys**, so a `max_turns` line
becomes an `InvalidSetting` ("unknown setting `max_turns`"). It therefore **leaves
the DSL entirely**: the `max_turns` field is deleted from the agent type, the
grammar no longer recognizes it, and `examples/agents.conf` drops it. (Nicety: the
Claude provider may special-case the key with the message "`max_turns` is not
supported by this worker; remove it" instead of the generic unknown-key hint —
Q-8.) The turn bound remains enforced by `RunOutcome::Unfinished` plus afkd's own
per-agent deadline, exactly as today.

---

## 8. Decision — naming sweep (helicopter → ground)

### 8.1 `engine/ports.rs` is a hexagonal-pattern filename — removed

`ports.rs` (and the paired "host" crate) is ports-and-adapters jargon, not a
concept. ripgrep names seams by what they abstract (`matcher.rs`, `sink.rs`). The
seams in `ports.rs` are split into concept-named modules, each holding the trait
plus its own value/error types:

| Seam(s) + types today (`engine/ports.rs`) | New concept module (`engine/`) |
|---|---|
| `CommandRunner`, `CommandStatus` | `command.rs` |
| `FileSystem` | `filesystem.rs` |
| `Worktrees`, `Worktree`, `WorktreeError` | `worktree.rs` |
| `Clock`, `WaitOutcome` | `clock.rs` |
| `SignalSource`, `Interrupt` | `interrupt.rs` (distinct from the control-flow `signal.rs`) |
| `ProcessGroups` | `process.rs` |
| `WorkflowRunner` | `step.rs` (renamed `StepRunner` — see 8.2) |
| `Worker`, `WorkerTask`, `RunOutcome`, `WorkerError`, `MockWorker` (from the merged worker crate) | `worker.rs` |

`ports.rs` is deleted. (`engine/signal.rs` keeps the control-flow `Signal`;
`interrupt.rs` owns the OS-interrupt seam — the two were only ever name-adjacent.)

### 8.2 `WorkflowRunner` vs the DSL — reconciled to `StepRunner`

The seam a trigger fires once per cycle runs the **service's `steps`** (the DSL
keyword for a body), not a named `workflow NAME { }`. `WorkflowRunner` invited the
misreading "runs a named workflow." Rename the **seam** `WorkflowRunner →
StepRunner` (method `run_once` kept); keep the `system` impl named `ServiceRunner`
(a service's step-runner over real adapters — "a `ServiceRunner` is-a
`StepRunner`" reads cleanly). The low-level stepper stays `engine::interp::Interpreter`.
Vocabulary after the sweep: `workflow` = a named reusable `Vec<Step>`; `service` =
the supervised unit; `steps` = a body; `Interpreter` executes steps; a
`StepRunner` runs one pass of a service's steps; a `Trigger` fires a `StepRunner`.

### 8.3 Full rename table

| Today | After | Why |
|---|---|---|
| crate `afkd-worker` | merged → `afkd-engine::worker` | tiny seam; belongs with the other core seams; removes a crate (supersedes ADR-0001 split) |
| crate `afkd-host` | → `afkd-system` (generic) + `afkd-claude` + `afkd-trello` | "host" is hexagonal jargon; split by responsibility |
| `engine/ports.rs` | concept modules (8.1) | kill the pattern filename |
| trait `WorkflowRunner` | `StepRunner` | match the DSL (`steps`), not `workflow NAME` |
| `config::AgentSpec` | `config::Agent` (shell) | no longer a Claude spec; a generic agent shell |
| enum `config::Trigger` (+ `Trello` variant, `kind()`) | struct `config::Trigger { kind, settings }` | generic shell |
| `config::CLAUDE_CLI` | deleted; `afkd_claude::WORKER_KIND` + `app::DEFAULT_WORKER_KIND` | vendor token out of the root |
| `config::TrelloTrigger` | `afkd_trello` validated settings (e.g. `BoardConfig`) | provider-owned |
| `config::{LifecycleAction, ListPosition}` | `afkd_trello::{LifecycleAction, ListPosition}` | provider-owned |
| `host::claude_worker` (file) | `afkd_claude` crate, `worker.rs` (+ `args.rs`, `classify.rs`) | vendor prefix redundant inside the vendor crate |
| `host::ClaudeWorker` | `afkd_claude::ClaudeWorker` | unchanged type name, new home |
| `host::{trello_client, trello_trigger, board}` | `afkd_trello::{client, trigger, board}` | drop the redundant `trello_` prefix |
| `host::TrelloTrigger` | `afkd_trello::trigger::BoardTrigger` | disambiguate (there were two `TrelloTrigger`s); name by what it triggers on |
| `WorkerTask.agent: AgentSpec` | `agent_name: String` + `worker_kind: String` | no vendor fields on the seam value |

`RunOutcome` variants keep their names (`Finished`/`Unfinished`/`NoReply`/
`CutShort`) but their docs are generalized away from Claude turn-limit phrasing.

---

## 9. Target module trees

```
afkd-config/src
  lib.rs        crate doc + re-exports (Agent, Trigger, Service, Workflow, Step,
                Prompt, Config, SettingsTree, SettingsValue, SettingsError, ConfigError, …)
  lexer.rs      text → tokens (unchanged)
  cursor.rs     token machinery (unchanged)
  grammar.rs    GENERIC productions: top-level kinds, service {root,trigger,steps},
                step keywords, and the uniform settings-block parser. No vendor keys.
  settings.rs   SettingsTree / SettingsValue / SettingsEntry / SettingsError + typed accessors
  resolve.rs    include-walk driver (unchanged)
  validate.rs   name uniqueness, service-needs-trigger, structural settings well-formedness,
                unknown CORE keys (service block). Vendor-key checks no longer live here.
  loader.rs     SourceLoader / FsLoader / MemoryLoader (unchanged)
  model.rs      Agent, Trigger (shell), Service, Workflow, Step, Prompt, Config
  suggest.rs    nearest() (now also used by SettingsTree::reject_unknown)
  error.rs      ConfigError (+ InvalidSetting { kind, key, line, problem })

afkd-engine/src
  lib.rs        crate doc + module DAG
  signal.rs     control-flow Signal (leaf)
  sync.rs       StopToken (leaf)
  context.rs    RunContext + sugar (leaf)
  worker.rs     Worker, WorkerTask, RunOutcome, WorkerError, MockWorker     (merged crate)
  command.rs    CommandRunner, CommandStatus            \
  filesystem.rs FileSystem                               |
  worktree.rs   Worktrees, Worktree, WorktreeError       |  the ex-"ports" seams,
  clock.rs      Clock, WaitOutcome                        > concept-named (8.1)
  interrupt.rs  SignalSource, Interrupt                  |
  process.rs    ProcessGroups                            |
  step.rs       StepRunner (the per-fire seam)          /
  interp.rs     Interpreter (executes &[Step])
  trigger.rs    Trigger seam + IntervalTrigger
  supervisor.rs Supervisor + Shutdown

afkd-system/src
  lib.rs        crate doc + re-exports
  command.rs    ShellCommandRunner       fs.rs        RealFileSystem
  worktree.rs   GitWorktrees             clock.rs     SystemClock
  signals.rs    SignalListener           registry.rs  Registry (spawn/register/kill_group/kill_all)
  service.rs    ServiceRunner (impl engine::StepRunner) + ScratchPolicy   (was runner.rs)

afkd-claude/src
  lib.rs        crate doc + `pub const WORKER_KIND = "claude"` + ClaudeWorker + factory
  worker.rs     ClaudeWorker (impl engine::Worker): spawn + deadline race + classify
  args.rs       settings → flags (EFFORTS, PERMISSION_MODES, build_args)  [pure]
  settings.rs   validate an Agent's settings → typed per-agent config     [pure]

afkd-trello/src
  lib.rs        crate doc + `pub const TRIGGER_KIND = "trello"` + factory
  trigger.rs    BoardTrigger (impl engine::Trigger): claim/resume/attempts/lifecycle
  board.rs      BoardClient seam (provider-internal) + Card/Comment/BoardError + MockBoard
  client.rs     TrelloClient (REST mapping behind BoardClient)
  settings.rs   validate Trigger settings → BoardConfig; LifecycleAction, ListPosition,
                derive_board_id                                            [pure]

afkd-app/src      lib.rs: load, service_plan, plan_run, Outcome, the provider
                    registry (worker/trigger factories + DEFAULT_WORKER_KIND), the
                    worker router, run().
crates/cli/src      args.rs / main.rs / render.rs (render gains the InvalidSetting banner)
```

---

## 10. Migration plan — small, independently gate-able slices

Each slice ends green: `cargo build`, `cargo test`, `cargo clippy --all-targets -D
warnings`, `cargo fmt --check`, `cargo doc --no-deps`, and the DAG stays one-way.
Each gets an SoC critique. Pure re-org slices come first so the semantic change
lands on a clean structure.

- **Slice A — seam hygiene (engine, no behavior change).** Split `ports.rs` into
  the concept modules (8.1); rename `WorkflowRunner → StepRunner`; reword
  Trello/Claude doc mentions in `engine`. Mechanical import updates only.

- **Slice B — fold the worker seam into engine.** Move
  `Worker`/`WorkerTask`/`RunOutcome`/`MockWorker` into `engine::worker`; delete
  the `afkd-worker` crate; repoint `host`/`app` imports. `WorkerTask` still
  carries `AgentSpec` here (shape unchanged) — purely a relocation.

- **Slice C — split `host` into `system` + `claude` + `trello`.** Create the three
  crates; move modules per §2/§9; delete `afkd-host`. App still wires by the
  existing `match Trigger::{Interval,Trello}` and still reads typed config
  (`AgentSpec`, `TrelloTrigger`). This achieves **crate-level vendor isolation**
  before the core change. (Trello's `board.rs` still imports `config::ListPosition`
  transitionally — removed in Slice F.)

- **Slice D — introduce the settings tree, populated alongside.** Add
  `config::settings` (+ generic grammar) and the `Agent`/`Trigger` shells, **but
  keep the existing typed fields too**, with the grammar filling both. Nothing
  downstream changes yet. Adds generic settings-tree unit/property tests.

- **Slice E — switch providers to the settings tree + stand up the registry.**
  `afkd-claude` and `afkd-trello` parse/validate from `settings` (not the
  typed fields); add `WORKER_KIND`/`TRIGGER_KIND` + factories; build the app
  provider registry + worker router + `ConfigError::InvalidSetting`; replace the
  `match` in `build_services`. The interval provider registers against
  `engine::IntervalTrigger`. The typed vendor fields are now unread.

- **Slice F — delete the dead vendor types from the core.** Remove from `config`:
  `TrelloTrigger`, `LifecycleAction`, `ListPosition` (now owned by `trello`),
  `CLAUDE_CLI`, the `Trigger::Trello` variant (collapse `Trigger` to the shell),
  `AgentSpec`'s Claude fields + `max_turns` (§7), and rename `AgentSpec → Agent`.
  Engine `interp` builds the generic `WorkerTask`. Move the relocated tests to the
  provider crates. **Core is now vendor-free** — grep for `trello`/`claude` over
  `config` + `engine` returns nothing but generic test kinds.

- **Slice G — docs + examples.** Update `examples/*.conf` to the regularized
  settings shape (braced `on_*`, no `max_turns`); refresh crate docs; add a "new
  vendor in 3 steps" note to the wiring crate doc.

Slices A–C are reversible re-orgs; D–F carry the semantic change with a populated
transitional bridge so no slice is ever red; G is cosmetic.

---

## 11. Superseded ADRs

- **ADR-0001** — the `config/worker/app/cli` crate layout and the standalone
  worker seam crate are superseded by the 7-crate set here (worker merged into
  engine; system/claude/trello split out). The error strategy (thiserror in libs,
  anyhow at the bin, no `unwrap` outside tests) is **unchanged** and extended with
  `ConfigError::InvalidSetting`.
- **ADR-0004** — §4 (`derive_board_id` in `config::model`) and §7 (`CLAUDE_CLI` in
  `config`) are superseded: both move out of the root (board-id → `afkd-trello`;
  default worker kind → `afkd-app`). §3 (reject unknown block properties) is
  **relocated, not dropped**: the core keeps it for core blocks (service); vendor
  blocks get the same strictness via `SettingsTree::reject_unknown` in provider
  validation.
- **ADR-0005** — §2's hexagonal vocabulary ("ports"/"host", and the implication of
  a core Board seam) is superseded by concept-named seams + `afkd-system` +
  provider crates; §6's Trello-trigger-as-host-adapter becomes the `afkd-trello`
  crate; the `WorkflowRunner` name is superseded by `StepRunner`; OQ5 (provisional
  crate names) is resolved by §3/§8. The concurrency model (§1), shutdown machine
  (§4), interpreter semantics (§5), and registry/deadline mechanics (§7) are
  **unchanged**.

---

## 12. Open questions (recorded, not guessed)

1. **`timeout`/`skills` — generic agent concept or worker-provider setting?**
   **RESOLVED: `timeout` is CORE-GUARANTEED.** It is a typed field
   `timeout: Duration` on the generic `Agent` shell (default 1h). The **engine**
   (not the provider) races every `Worker::run` call against it on a thread and, on
   expiry, calls `ProcessGroups::kill_group(run_token)` then maps the run to
   `CutShort`. The deadline race therefore MOVES out of `afkd-claude` into the
   engine's `RunAgent` path, so any worker — even a hung/misbehaving one — is bounded.
   `skills` stays a Claude-provider setting (it is Claude-flavored skill discovery).
2. **DSL surface regularization.** **RESOLVED: accepted.** `on_*`
   lifecycle values use the block form (`on_start { move_to … }`); the uniform
   `key (scalar|list)? block?` grammar holds everywhere.
3. **`interval` as an app-registered provider** (chosen, for uniform wiring)
   pointing at `engine::IntervalTrigger`, vs. the engine self-registering its
   built-in. The impl stays in engine either way.
4. **One `afkd-providers` crate vs. two provider crates.** Chosen: two (an
   explicit shape; allows feature-gating a vendor out). Revisit only if the
   provider count grows enough that a shared `providers` umbrella reduces churn.
5. **Generic task-board seam.** Board is provider-internal now. If a second board
   vendor appears (Jira/GitHub Projects), promote a generic task-board seam to a
   shared crate then — not pre-emptively.
6. **Default worker kind location.** Chosen: `app::DEFAULT_WORKER_KIND =
   afkd_claude::WORKER_KIND`. Alternative: make "no `worker` ⇒ error" and force
   every agent to name its kind (more explicit, less convenient).
7. **Worker router home.** Chosen: app (part of the registry). A generic
   route-by-string `Worker` could instead live in `engine::worker` as reusable
   infrastructure; kept in app to concentrate all wiring.
8. **`max_turns` rejection message.** Chosen: a friendly provider-specific "not
   supported, remove it" beats the generic unknown-key hint. Confirm wording.

---

## 13. Consequences

- **Adding GitHub/GitLab/Jira/… touches neither config nor engine.** It is a new
  provider crate implementing `Worker` or `Trigger`, plus one registry line and a
  dependency edge in `afkd-app`. This is the concrete payoff and the acceptance
  test for the whole redesign.
- **The core is provable.** After Slice F, `rg -i 'trello|claude'` over
  `crates/config` and `crates/engine` returns only generic test fixtures — the
  leak is closed by construction (the dependency arrows physically
  prevent re-introduction).
- **Bad vendor settings become first-class config errors** with source lines,
  surfaced before any run, through the existing structured banner — strictly
  better diagnostics than the old "silently default / runtime surprise" risk.
- **Two extra crates** is more manifest ceremony than today, but it buys the
  compile-enforced vendor boundary that is the priority, mirroring how
  ripgrep isolates `grep-regex` from `grep-pcre2` behind one `Matcher`.
- **The settings tree is slightly less type-safe at parse time** (the core no
  longer rejects an unknown Trello key during `load`), but the strictness is fully
  recovered at wiring time via `reject_unknown`, and it is the price of the core
  knowing no vendor — exactly the trade the settled decision asks for.
