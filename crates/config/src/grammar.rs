//! Pure recursive-descent productions for the DSL (ADR-0002, ADR-0006 §4/§5).
//!
//! [`parse`] turns one file's token slice into its top-level items in source
//! order. It is a pure `&[Token] -> ParsedFile` transform: it knows nothing
//! about loaders, other files, or cross-file state.
//!
//! The line it draws is **parse-recoverability**, not syntax-vs-semantics: it
//! rejects in place only the faults it cannot parse past, and records the rest
//! for [`crate::validate`]. An unknown step/definition *keyword* selects which
//! sub-production to run, so the grammar cannot continue and faults immediately;
//! an unknown *property* of a core block sits in a `key value` statement it can
//! skip past, so that is recorded as data and deferred. An `include` directive
//! is likewise recognized and returned as a deferred [`Item::Include`] target
//! (with its source line); reading and splicing the referenced file is the
//! include-walk driver's job ([`crate::resolve`]).
//!
//! The **agent and service levels are fixed-key core blocks** (`{timeout,
//! worker}` and `{work_dir, trigger, run, init, cleanup}`): a key
//! outside that set is recorded for
//! [`crate::validate`] to reject, never folded into settings. The **vendor-blind
//! generic settings tree** lives one level in — the body of a `trigger <kind> {
//! … }` and of a `worker <kind> { … }` — parsed following the uniform shape
//! `entry := KEY value? block?` (ADR-0007 §2/§6), where a value is one or more
//! space-separated atoms and the block is read literally beside it (no fold), and
//! never recognizing a vendor key.
//! Each provider validates its own settings later (ADR-0006 §4/§6), so an unrecognized vendor key is a wiring-time configuration error, not
//! a parse error.
//!
//! Every core property is **single-instance**: a repeated [`SERVICE_KEYS`] or
//! [`AGENT_KEYS`] statement is parse-recoverable (the grammar reads past the
//! duplicate), so it too is recorded — as a [`DuplicateBlock`] — and rejected by
//! [`crate::validate`] rather than silently overwriting the first. The rule has one spelling, [`Parser::claim_key`], and it holds for a
//! scalar (`work_dir "/srv"`) exactly as for a block (`env { … }`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::cursor::{
    describe, expect_def_name, expect_name, expect_open_brace, expect_value, parse_duration,
    read_opt_value, read_value, skip_statement, Cursor, DefName,
};
use crate::error::{ConfigError, GuardLead};
use crate::lexer::{TokKind, Token};
use crate::model::*;
use crate::settings::{SettingsEntry, SettingsTree, SettingsValue};

/// Cap on how deeply blocks (`times`/`if`/`in_worktree`/`run`, and nested
/// settings blocks) may nest.
///
/// The recursive-descent productions descend one stack frame per nested block;
/// without a bound, deeply nested (but otherwise valid) input would overflow
/// the stack and abort the process. Exceeding this limit instead yields a clean
/// [`ConfigError::NestingTooDeep`]. Far deeper than any hand-written config.
pub(crate) const MAX_NESTING_DEPTH: usize = 128;

// The valid keyword sets, kept beside the productions that recognize them so a
// "did you mean …?" suggestion is computed where the keys are actually known.
// (SoC: the renderer never sees these lists; it only formats the chosen hint.)
//
// Only CORE blocks have a fixed key set: the service level and the agent level.
// A `trigger`/`worker` body is a vendor-blind generic settings tree, so it has
// no key list here — strictness for those lives in each provider's validation
// (ADR-0006 §4/§6).

/// Top-level definition kinds.
pub(crate) const DEFINITION_KINDS: &[&str] = &["workflow", "service", "agent", "sandbox", "queue"];
/// Step keywords valid inside a workflow/service body. The execution-context
/// wrappers carry the `in_` prefix (`in_worktree`/`in_sandbox`/`in_parallel`,
/// ADR-0015 §3); `if`/`times`/`break` stay bare. `worktree` was renamed to
/// `in_worktree` (ADR-0015 §3): a config still using `worktree` faults as an
/// unknown step with no "did you mean …?" hint (the rename is past the
/// near-typo bound, and the parser does not remember former keywords). The
/// `afkd_` prefix marks the daemon/service lifecycle verbs (ADR-0052 §3): the two
/// nullary verbs act on *afkd* itself — `afkd_quit` quits, `afkd_reload` reloads
/// the config in place; `afkd_queue` sets one shared *lane's* width (§11); and the
/// four operand-taking verbs each act on *one service*. `run_plugin` is afkd's
/// own word for dispatching to an installed plugin (ADR-0082, amending §3): the
/// keyword is always known to the parser, so the grammar stays closed and a file
/// naming a plugin this host has not installed still parses here and faults at
/// load time instead.
pub(crate) const STEP_KEYWORDS: &[&str] = &[
    "run_agent",
    "run_workflow",
    "run_cmd",
    "run_plugin",
    "path_exists",
    "is_file",
    "is_dir",
    "delete_file",
    "delete_dir",
    "create_dir",
    "break",
    "afkd_quit",
    "afkd_reload",
    "afkd_queue",
    "afkd_start",
    "afkd_stop",
    "afkd_restart",
    "afkd_trigger",
    "in_worktree",
    "in_sandbox",
    "if",
    "times",
    "sleep",
    "in_parallel",
    "in_env",
    "fail",
    "foreach",
];
/// The **command** step keywords (ADR-0033 §2): the fallible filesystem/shell
/// operations — and `run_plugin`, the one plugin dispatch (ADR-0082, amending
/// §3) — that take an operand plus an optional prop bag and may stand as an `if`
/// guard. A guard's leading word must be one of these keywords (ADR-0038); any
/// other leading token is a load-time fault.
pub(crate) const COMMAND_KEYWORDS: &[&str] = &[
    "run_cmd",
    "run_plugin",
    "path_exists",
    "is_file",
    "is_dir",
    "delete_file",
    "delete_dir",
    "create_dir",
];

/// Where a command step is being parsed, which is what decides whether a
/// following `{` is its prop bag (ADR-0053 §5). Chosen once per guard by
/// [`Parser::parse_guard`] and threaded down to [`Parser::wants_bag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BagPos {
    /// A step in a body: a same-line `{` is always the bag.
    Statement,
    /// The single command of a non-compound guard: the `{` is the bag only when a
    /// second block (the if-body) follows it.
    GuardSolo,
    /// A leaf inside `&&`/`||`/`not`/parens: a `{` is never the bag.
    GuardCompound,
}
/// Properties of a `service` block — the spellings used as the "did you mean …?"
/// candidate set (so a typo is steered toward these). `work_dir` is the working
/// location; `run`/`init`/`cleanup` are the lifecycle step bodies (ADR-0012 §2):
/// `run` is the per-run body, the once-at-start body (`init`), and the
/// once-at-stop body (`cleanup`). `steps` is **removed** — a config still using it
/// is rejected as an unknown service key (ADR-0012 §3, a hard break). The
/// service-level `sandbox NAME`
/// property is re-added as **strict sugar over an outermost `in_sandbox NAME`**
/// wrapped around each lifecycle body (see the ADR-0015 amendment note): it
/// introduces no new confinement semantics and composes via the meet, so at runtime
/// there is still only the `in_sandbox` mechanism — `sandbox` (top-level) still
/// *defines* a policy, `in_sandbox` (and now the service property, its sugar)
/// *applies* it. The property is re-added at the **service level only**; `agent`/
/// `run_agent`/`run_cmd` stay removed (ADR-0015 §3).
///
/// **Every key here is single-instance.** Writing one twice in a service keeps the
/// first and records the repeat as a [`DuplicateBlock`] (see
/// [`Parser::claim_key`]), so a second `env { … }` can never quietly delete the
/// first block's bindings — the way to add bindings is more lines in the one
/// block. A key added to this set gets that rule with it.
pub(crate) const SERVICE_KEYS: &[&str] = &[
    "work_dir",
    "trigger",
    "run",
    "init",
    "cleanup",
    "env",
    "autostart",
    "persist_runs",
    "stop_on_error",
    "sandbox",
    "queue",
    "instances",
    "icon",
    "description",
];
/// The bare-word `password` sentinel that opts a `bind { … }` TCP endpoint **out**
/// of its shared secret, leaving it deliberately unauthenticated (ADR-0060 §6
/// amendment, 2026-07-20). Recognized only as a lone `TokKind::Word` — a quoted
/// `password "none"` (or an `@`-reference that expands to `none`) is a literal
/// password of that text, so an interpolation can never produce the sentinel. A
/// DSL seam where quotedness is load-bearing.
pub(crate) const PASSWORD_NONE: &str = "none";
/// The `bind { … }` key the [`PASSWORD_NONE`] sentinel attaches to, as the
/// `(key, word)` pair [`Parser::parse_settings_block_sentinel`] takes.
pub(crate) const BIND_PASSWORD_SENTINEL: (&str, &str) = ("password", PASSWORD_NONE);
/// Properties of an `agent` block. The agent level is a fixed-key core block; vendor settings nest inside its `worker` block, so any
/// other key here is a recorded unknown property, not a setting. Both keys are
/// single-instance, on the same rule as [`SERVICE_KEYS`].
pub(crate) const AGENT_KEYS: &[&str] = &["timeout", "worker"];
/// The override keys a `run_agent NAME { … }` block may carry (ADR-0007 §4.1/§6).
/// `prompt`/`prompt_file` are the call-site prompt; `timeout` retunes the
/// deadline; `worker { … }` is a **kindless** prop bag of worker-setting
/// overrides. Any other top-level key is an unknown-override fault with a "did you
/// mean …?" hint, exactly as in the agent body.
pub(crate) const AGENT_OVERRIDE_KEYS: &[&str] = &["prompt", "prompt_file", "timeout", "worker"];

/// The props a `run_cmd "…" { … }` prop bag may carry (ADR-0037/ADR-0040, the
/// minimal ADR-0033 command-step prop-bag slice). `timeout` bounds an awaited
/// command; `detached` (ADR-0040) launches it in the background and returns. Any
/// other key is an unknown-property fault with a "did you mean …?" hint, exactly
/// as in the agent override.
pub(crate) const RUN_CMD_KEYS: &[&str] = &["timeout", "detached"];

/// The props a service's `queue NAME { … }` reference bag may carry: `priority` names
/// the level this service waits at on that lane (`high`/`normal`/`low`). Any other key
/// is an unknown-property fault with a "did you mean …?" hint, exactly as in the
/// `run_cmd` bag.
///
/// Deliberately **not** shared with [`QUEUE_DEF_KEYS`]: the level is the service's place
/// on a lane, the width is the lane's own, and one bag would let each be written where it
/// means nothing.
pub(crate) const QUEUE_KEYS: &[&str] = &["priority"];

/// The props a top-level `queue NAME { … }` **declaration** bag may carry: `parallelism`
/// is how many runs may hold the lane at once (a whole number, 1 by default). Any other
/// key takes the same unknown-property path [`QUEUE_KEYS`]' does, so a misspelling still
/// gets its "did you mean …?" hint.
pub(crate) const QUEUE_DEF_KEYS: &[&str] = &["parallelism"];

/// The props a per-service lifecycle verb's optional same-line bag may carry
/// (ADR-0052 §3): `wait` blocks until the supervisor confirms the action, and
/// `timeout` bounds that wait. Any other key is an unknown-property fault with a
/// "did you mean …?" hint, exactly as in the `run_cmd` bag.
pub(crate) const LIFECYCLE_KEYS: &[&str] = &["wait", "timeout"];

/// The boolean props each fallible command step declares (ADR-0033 §2). An
/// undeclared key is recorded as an [`UnknownProperty`] (with a did-you-mean
/// hint) and rejected by [`crate::validate`]; a declared key's value is validated
/// as a boolean at parse time. The three filesystem predicates (`path_exists`/
/// `is_file`/`is_dir`) declare none — an empty bag is a no-op and any key in it
/// is undeclared.
pub(crate) const PREDICATE_KEYS: &[&str] = &[];
pub(crate) const DELETE_FILE_KEYS: &[&str] = &["force"];
pub(crate) const DELETE_DIR_KEYS: &[&str] = &["recurse", "force"];
pub(crate) const CREATE_DIR_KEYS: &[&str] = &["create_parents"];

/// The typed props parsed out of a `run_cmd` prop bag (ADR-0037/ADR-0040):
/// `timeout` (default `None` ⇒ no deadline) and `detached` (default `false` ⇒
/// today's awaited behaviour). The two are mutually exclusive, enforced in
/// [`Productions::parse_run_cmd_props`].
#[derive(Default)]
struct RunCmdProps {
    timeout: Option<Duration>,
    detached: bool,
}

/// The typed props parsed out of a lifecycle verb's prop bag (ADR-0052 §3): `wait`
/// (`None` ⇒ the target-dependent default) and `timeout` (`None` ⇒ unbounded).
/// Both are parsed to the ADR's final shape here; [`crate::validate`] gates the
/// half this release's fire-and-forget dispatch cannot honour.
#[derive(Default)]
struct LifecycleProps {
    wait: Option<bool>,
    timeout: Option<Duration>,
}

/// One file's parse result: its top-level items, in source order, plus any
/// unrecognized block properties recorded for the validation pass.
pub(crate) struct ParsedFile {
    /// Definitions and deferred include targets, in the order they appear.
    pub items: Vec<Item>,
    /// Unrecognized block properties, in encounter order. The grammar records
    /// (rather than rejects) these so the semantic pass can fault on them; a
    /// malformed *key* is a semantic concern, not a syntactic one.
    pub unknown_props: Vec<UnknownProperty>,
    /// Repeated single-instance blocks (a second `worker` in an agent or
    /// `trigger` in a service), in encounter order. Recorded rather than rejected
    /// for the same reason: the grammar reads past the duplicate, so the fault is
    /// deferred to the semantic pass instead of silently overwriting the first.
    pub duplicate_blocks: Vec<DuplicateBlock>,
    /// Wholly-absent required blocks (a `service` without `run`, an `agent` without
    /// `worker`), in encounter order — the same record-then-validate idiom as
    /// `unknown_props`/`duplicate_blocks` (D1).
    pub missing_required: Vec<MissingBlock>,
}

/// An unrecognized property key encountered inside a core block, recorded by the
/// grammar for [`crate::validate`] to reject.
pub(crate) struct UnknownProperty {
    /// The unrecognized key.
    pub key: String,
    /// Line the key appears on.
    pub line: usize,
    /// The kind of block it appeared in (`service`, `workflow-step`).
    pub context: &'static str,
    /// The nearest valid key for this block, when `key` is a plausible typo.
    pub suggestion: Option<String>,
    /// The source file the key was written in. A `PathBuf::new()` placeholder at
    /// parse time (the grammar sees no file identity), always overwritten by
    /// [`crate::resolve::Walk::splice`] — the sole parse→raw path, the same seam
    /// `stamp_fail_file` stamps [`Step::Fail`] at — with the actual including file,
    /// so a typo in an `include`d file is located at that file, not the root
    /// (mirroring `Step::Fail`'s file slot). This is the canonical exemplar of the
    /// file-stamping seam; the other grammar records that carry a `file` slot
    /// (`MissingBlock`, `DuplicateBlock`, `RawService`) ride the identical splice.
    pub file: PathBuf,
}

/// Recorded (not raised) at the close of the definition, keyed on the parser's own
/// "did I see it" locals — an **empty-but-written** block sets those and so records
/// nothing (the D1 "written, not non-empty" rule).
pub(crate) struct MissingBlock {
    /// The kind of definition the block is missing from (`service` or `agent`).
    pub owner: &'static str,
    /// Name of the owning definition.
    pub name: String,
    /// The absent required block keyword (`run` or `worker`).
    pub block: &'static str,
    /// Line of the definition header the block should sit in.
    pub line: usize,
    /// The source file the definition was written in. A `PathBuf::new()`
    /// placeholder at parse time, overwritten by [`crate::resolve`]'s splice with
    /// the including file (the same seam as [`UnknownProperty::file`]).
    pub file: PathBuf,
}

/// A repeated single-instance core property recorded by the grammar for
/// [`crate::validate`] to reject: any [`SERVICE_KEYS`] statement written twice in
/// one service, or any [`AGENT_KEYS`] statement written twice in one agent. A
/// scalar (`work_dir "/srv"`) and a block (`env { … }`) ride the same record —
/// both name one property that the definition may set once.
pub(crate) struct DuplicateBlock {
    /// The repeated property keyword (`work_dir`, `env`, `worker`, …).
    pub keyword: &'static str,
    /// The kind of definition it appeared in (`agent` or `service`).
    pub owner: &'static str,
    /// Name of the owning definition, for the diagnostic.
    pub name: String,
    /// Line of the first (kept) block.
    pub first_line: usize,
    /// Line of the repeated block.
    pub second_line: usize,
    /// The source file the owning definition was written in. A `PathBuf::new()`
    /// placeholder at parse time, overwritten by [`crate::resolve`]'s splice with
    /// the including file (the same seam as [`UnknownProperty::file`]).
    pub file: PathBuf,
}

/// A top-level item: a file-local definition or a deferred `include` target.
///
/// Returning definitions and includes interleaved in source order lets the
/// driver splice an included file's definitions in at the exact point of
/// reference, preserving encounter order across the whole include graph.
///
/// `Clone` is derived so the loop pass ([`crate::loops`]) can stamp a `foreach`
/// body's definitions out once per map entry (ADR-0061 §7) — every payload
/// (`Workflow`/`Step`/`SettingsTree`/…) already derives it.
#[derive(Clone)]
pub(crate) enum Item {
    /// A workflow definition.
    Workflow(Workflow),
    /// A service definition, before its trigger is required (see [`RawService`]).
    /// Boxed: `RawService` is by far the largest `Item` variant (it carries three
    /// lifecycle bodies), so boxing it keeps the enum small (clippy `large_enum_variant`).
    Service(Box<RawService>),
    /// An agent definition (the generic [`Agent`] shell).
    Agent(Agent),
    /// A named confinement-policy definition (the vendor-blind [`Sandbox`]).
    Sandbox(Sandbox),
    /// A named mutual-exclusion lane (the bodyless [`Queue`]).
    Queue(Queue),
    /// An unresolved `include "target"` directive and the line it appears on.
    Include {
        /// The literal include target written in the source.
        target: String,
        /// Line the `include` directive appears on.
        line: usize,
    },
    /// A top-level `runs_dir <path>` directive: the process-global root under which
    /// every service's run tree lives. Stored as the raw path atom + its line (see
    /// [`RunsDirSetting`]); the value is const-substituted (`@{HOME}`) by the
    /// post-merge pass, exactly like a `work_dir`, and resolved to a filesystem
    /// anchor by the app.
    RunsDir(RunsDirSetting),
    /// A top-level `const NAME value…` directive binding a name to a value
    /// (ADR-0051), a non-definition directive beside `include` / `runs_dir`. The
    /// value is the raw, pre-substitution atom run; a `const`
    /// may reference other consts, resolved by the post-merge pass
    /// ([`crate::consts`]), not here.
    Const(RawConst),
    /// A top-level `map NAME { <key> <atom>… }` directive (ADR-0061 §2): a keyed
    /// table of fixed-arity atom rows, the raw material a later `foreach` stamps a
    /// block out over. Collected into `raw.maps` beside [`Item::Const`] and, like a
    /// `const`, never lowered into a [`Config`](crate::model::Config) — this slice
    /// carries it and drops it (the loop pass that consumes it is a later slice).
    Map(RawMap),
    /// A top-level `foreach k v… in NAME { <definitions> }` directive (ADR-0061 §4,
    /// top-level position): a body of definitions stamped out once per entry of the
    /// named [`RawMap`], captured **un-stamped** here and expanded by the loop pass
    /// ([`crate::loops`]) before the const pass runs. Like [`Item::Map`], it never
    /// lowers into a [`Config`](crate::model::Config) — the pass replaces it with the
    /// ordinary definitions its body produces.
    ForEach(RawForEach),
    /// A top-level host `bind { … }` block (ADR-0060): where the afkd server listens
    /// for clients. The body is a vendor-blind [`SettingsTree`] stored opaquely (see
    /// [`BindSetting`]); config-core reads no key — the wiring layer parses `listen`/
    /// `password` and binds the socket, mirroring how a `sandbox` body is opaque.
    Bind(BindSetting),
    /// A top-level client `top { … }` block (ADR-0060): which server the local `afkd
    /// top` client connects to. Stored opaquely like [`Item::Bind`] (see
    /// [`TopSetting`]); the wiring layer reads `endpoint`/`password` later.
    Top(TopSetting),
    /// A top-level `plugin NAME { … }` block (ADR-0082 §1): the settings one
    /// installed **companion** plugin is configured with. A named block whose body is
    /// a vendor-blind [`SettingsTree`] stored opaquely (see [`PluginBlock`]) — the
    /// grammar recognizes no key inside and knows nothing about what is installed;
    /// the app layer resolves the name and judges the keys against the plugin's
    /// manifest.
    Plugin(PluginBlock),
    /// A top-level `keys { … }` block (keybindings slice 1): the process-wide TUI
    /// keybinding overrides. The body is a vendor-blind [`SettingsTree`] stored
    /// opaquely (see [`KeysSetting`]), exactly like [`Item::Bind`] — the grammar
    /// recognizes no scope/action inside; [`crate::keymap`] resolves and validates it
    /// at `validate` time. May appear more than once (each block is a patch), lowered
    /// and merged in load order.
    Keys(KeysSetting),
}

/// A top-level `const` directive as parsed, before the post-merge substitution
/// pass resolves its references (ADR-0051).
#[derive(Clone)]
pub(crate) struct RawConst {
    /// The const identifier (a bare `Word`; uppercase is convention, not enforced).
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Read by scope-aware lookup (§3): a reference inside this const's
    /// own value resolves in this namespace first, then globally.
    pub namespace: String,
    /// The raw atom run written as the value, verbatim — before any substitution.
    /// One atom is a scalar, many a list; a reference (`@OTHER`) is still literal
    /// here and resolved by [`crate::consts`].
    pub atoms: Vec<String>,
    /// Source line of the `const` keyword (for diagnostics).
    pub line: usize,
}

/// A top-level `map` directive as parsed (ADR-0061 §2), before the loop pass that
/// consumes it exists. A keyed table: the first atom of each entry is its unique
/// key, the rest its fixed-arity value row, both stored **raw / pre-substitution**
/// exactly as [`RawConst::atoms`] are — an `@{env:…}`/`@{OTHER}` atom rides through
/// verbatim, resolved by the later const pass, never at map-parse time.
#[derive(Clone)]
pub(crate) struct RawMap {
    /// The map name (a bare `Word` or quoted `Str`, via [`expect_name`], ADR-0061 §8).
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Read by qualified/duplicate lookup (`check_unique_map_names`).
    pub namespace: String,
    /// The entries in source (encounter) order; a `foreach` iterates them in order,
    /// read by the loop pass ([`crate::loops`]) to bind its per-iteration variables.
    pub entries: Vec<MapEntry>,
    /// Source line of the `map` keyword (for diagnostics).
    pub line: usize,
    /// The map's position in **merged directive order** — a single counter ticked
    /// per `map`/`foreach` at splice ([`crate::resolve::stamp_definition`]), `0` at
    /// parse. The loop pass compares it against a `foreach`'s `order` to enforce
    /// "a map must be declared before it is used" (ADR-0061 §7); a forward reference
    /// (map `order` greater than the `foreach`'s) is a `MapUsedBeforeDeclared` fault.
    pub order: usize,
}

/// One `<key> <atom>…` row of a [`RawMap`]. The key/value split is made at parse
/// time — the key is the first atom, the value the remaining atoms — so the loop
/// pass reads the value-atom count for its arity check for free.
#[derive(Clone)]
pub(crate) struct MapEntry {
    /// The entry's key: the first atom, unique within the map.
    pub key: String,
    /// The entry's value: the remaining atoms, raw / pre-substitution, at least one
    /// (a bare key with no value is a [`ConfigError::MapEntryMissingValue`] fault).
    pub value: Vec<String>,
    /// Source line of the entry's first (key) atom (for diagnostics).
    pub line: usize,
}

/// A top-level `foreach k v… in NAME { <definitions> }` directive as parsed
/// (ADR-0061 §4, top-level position), before the loop pass ([`crate::loops`])
/// expands it. The loop variables and the map name form the header; the body is a
/// run of ordinary [`Item`] definitions captured **un-stamped**, cloned and
/// interpolated once per map entry at expansion time.
#[derive(Clone)]
pub(crate) struct RawForEach {
    /// The loop variables, in header order: the first binds each entry's key, the
    /// rest its value atoms, positionally (ADR-0061 §4). Zero variables parse and
    /// fault downstream as an arity mismatch against every (non-empty) entry.
    pub vars: Vec<String>,
    /// The name of the [`RawMap`] this loop iterates (a bare `Word` or quoted `Str`
    /// via [`expect_name`]). Undefined at expansion ⇒ `UndefinedForeachMap`.
    pub map: String,
    /// The body definitions, un-stamped and pre-substitution. Only the five
    /// definition kinds parse here (a non-definition lead is a
    /// [`ConfigError::ForeachBodyNotDefinition`] fault, ADR-0061 §14); the loop pass
    /// clones this list per entry, substitutes the loop variables, and stamps the
    /// results into `raw`.
    pub body: Vec<Item>,
    /// Source line of the `foreach` keyword (for the header-level diagnostics).
    pub line: usize,
    /// The directive's position in **merged order**, assigned at splice from the
    /// same counter as [`RawMap::order`] (`0` at parse); see that field.
    pub order: usize,
}

/// A service's `instances` operand as parsed (ADR-0047): a whole number, or the word
/// `auto`.
///
/// The two spellings share one naming scheme ([`crate::model::instance_name`]) and
/// differ only in *when* the copies exist: a `Fixed(n)` expands into n whole services at
/// load, while `Auto` yields copy 0 alone and leaves the growing and retiring to the
/// app's pool controller.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RawInstances {
    /// `instances N`: exactly N copies, materialized at load. The count is unbounded
    /// here — the `1..=MAX_INSTANCES` range is a [`crate::validate`] bounds check.
    Fixed(usize),
    /// `instances auto`: the elastic pool. Takes no number (`instances auto 5` leaves
    /// the `5` on the unknown-property path, a hard fault under strict-prop).
    Auto,
}

/// A service as parsed, before semantic validation.
///
/// The trigger is optional here: the "a service must have a trigger" rule is a
/// semantic check enforced by [`crate::validate`] over the merged config, not by
/// the grammar.
#[derive(Clone)]
pub(crate) struct RawService {
    /// The service's top-level name.
    pub name: String,
    /// ADR-0072 §1: the namespace split off a bare `ns::name`; empty for a bare or
    /// quoted name. Read by qualified/local-first resolution and duplicate keying.
    pub namespace: String,
    /// Source line of the definition header.
    pub line: usize,
    /// The source file the service was written in. A `PathBuf::new()` placeholder at
    /// parse time, overwritten by [`crate::resolve`]'s splice with the including file
    /// (the same seam as [`UnknownProperty::file`]), so a semantic fault raised over a
    /// service defined in an `include`d file is located at that file, not the root.
    pub file: PathBuf,
    /// Working location; defaults to the current directory (`.`). Declared with the
    /// `work_dir` key (the internal field name `root` predates the rename).
    pub root: PathBuf,
    /// Source line of the declared `work_dir` key token, or `None` when the
    /// key was absent. It exists solely so [`crate::validate`] can distinguish a
    /// *declared* relative path (a fault) from the *absent-key* default `.` (not a
    /// fault): both lower `root` to `PathBuf::from(".")`, so the resolved field alone
    /// cannot tell `work_dir "."` from an omitted key.
    pub work_dir_line: Option<usize>,
    /// The trigger shell, if one was declared.
    pub trigger: Option<Trigger>,
    /// Whether the service is armed and running at process boot (`autostart`,
    /// ADR-0043); defaults to `true` (an absent key ⇒ today's always-armed service).
    pub autostart: bool,
    /// Whether a successful run's `runs/<service>/<run-id>/` dir is kept
    /// (`persist_runs`); defaults to `true` (an absent key ⇒ today's always-persisted
    /// run). When `false`, a **successful** keyless run deletes its own run dir at
    /// teardown; a **faulted** run keeps it for debugging.
    pub persist_runs: bool,
    /// Whether the **first** faulted run of `run` stops the service
    /// (`stop_on_error`); defaults to `false` (an absent key ⇒ today's service, which
    /// keeps running regardless). Covers the `run` body only: `init` keeps its
    /// hardwired crash gate and a `cleanup` fault stays best-effort.
    pub stop_on_error: bool,
    /// How this service's copies are sized (`instances N` or `instances auto`,
    /// ADR-0047); defaults to `Fixed(1)` (an absent key ⇒ today's single service, no
    /// suffix). A parsed count is unbounded here — the `1..=MAX_INSTANCES` range
    /// is a `validate` bounds check ([`crate::validate`]) reporting against this one
    /// authored block, and the N-fold textual expansion happens at lower/resolve time.
    /// `Auto` expands to copy 0 alone and stamps [`crate::model::Service::pool`], the
    /// one thing runtime learns about `instances`.
    pub instances: RawInstances,
    /// The service-level environment baseline (`env { … }`, ADR-0023); empty by
    /// default.
    pub env: Vec<EnvBinding>,
    /// The whole-service confinement policy (`sandbox NAME`, ADR-0015 §2), or `None`
    /// when the service names none; strict sugar over an outermost `in_sandbox NAME`
    /// desugared by the app layer.
    pub sandbox: Option<String>,
    /// The cross-service mutual-exclusion lane (`queue NAME`), or `None` when the
    /// service names none. Carried through to [`Service::queue`], where `validate`
    /// stamps the **resolved** canonical name over what was written here.
    pub queue: Option<String>,
    /// The level named in the lane reference's optional `{ priority … }` bag, or the
    /// [`QueuePriority::default()`] a bare `queue NAME` carries. Flat beside the name
    /// rather than folded into a struct: both raw-lane walkers (`consts`' `@CONST`
    /// substitution and `loops`' `foreach` clone) read the name alone, and `validate`
    /// fuses the pair into a [`crate::QueueRef`]. Inert while `queue` is `None`.
    pub queue_priority: QueuePriority,
    /// Source line of the declared `queue` key token, or `None` when the key was
    /// absent — the exact shape (and reason) [`Self::work_dir_line`] has. It exists so
    /// an unresolvable name faults at the line the operator wrote it on, and so a
    /// `@CONST` inside the value is sited there rather than at the service header.
    pub queue_line: Option<usize>,
    /// The service's `afkd top` icon (`icon STRING`), or `None` when the service names
    /// none — lowering then defaults it to 🔹. A free interpolable scalar; unlike the
    /// namespace it is cosmetic, not identity. `validate` rejects control chars, an
    /// empty/zero-width value, and one wider than 8 display cells.
    pub icon: Option<String>,
    /// The service's own sentence (`description STRING`), or `None` when the service
    /// names none — lowering then defaults it to the empty string and the info page
    /// draws no `About` band. A free interpolable scalar, cosmetic like [`Self::icon`];
    /// `validate` rejects control chars, an empty/whitespace-only value, and one past
    /// 200 characters.
    pub description: Option<String>,
    /// The body run once at service start (`init`, ADR-0012 §2); empty by default.
    pub init: Vec<Step>,
    /// The body run each time the trigger runs. Declared with the `run` key (the
    /// internal field name `on_trigger` predates the rename of `steps` — ADR-0012 §3).
    pub on_trigger: Vec<Step>,
    /// The body run once at service stop (`cleanup`, ADR-0012 §2); empty by default.
    pub cleanup: Vec<Step>,
    /// The service's **merged order** (see [`crate::raw::RawConfig::directive_order`]):
    /// `0` at parse, stamped at splice, so a `@CONST` in this body can be told from a
    /// `const` declared later in merged order (the declare-before-use rule, ADR-0051).
    pub order: usize,
}

/// Parse one file's tokens into its top-level items.
///
/// Pure: no I/O, no cross-file state. Returns the first syntactic fault it meets.
pub(crate) fn parse(tokens: &[Token]) -> Result<ParsedFile, ConfigError> {
    let mut p = Productions::new(tokens, false);
    let items = p.parse_top_level()?;
    Ok(ParsedFile {
        items,
        unknown_props: p.unknown,
        duplicate_blocks: p.duplicates,
        missing_required: p.missing_required,
    })
}

/// Parse one file's tokens in **panic-mode recovery**: instead of returning the
/// first syntactic fault, collect every trustworthy one and keep going, returning
/// the partial [`ParsedFile`], the accumulated faults in source order, and whether a
/// fatal fault cut the scan short (`stopped_early`).
///
/// Recovery is **additive** — it only activates on the error path. The happy path is
/// byte-identical to [`parse`] (the same production functions, the same leaf parsers);
/// only the body-loop error handling differs. A recoverable fault syncs to the loop's
/// sync point (a top-level definition keyword, or the next statement inside a block),
/// records one finding, and resumes, with a cascade guard swallowing the phantom
/// `expected …` chain a desync would spew. A fatal fault (a lost brace balance, a
/// nesting/depth backstop) records one finding, sets `stopped_early`, and stops — the
/// count is only trustworthy when the scan reached EOF cleanly.
pub(crate) fn parse_recovering(tokens: &[Token]) -> (ParsedFile, Vec<ConfigError>, bool) {
    let mut p = Productions::new(tokens, true);
    let items = p.parse_top_level_collecting();
    (
        ParsedFile {
            items,
            unknown_props: p.unknown,
            duplicate_blocks: p.duplicates,
            missing_required: p.missing_required,
        },
        p.errors,
        p.stopped_early,
    )
}

/// Whether `word` is a top-level **sync point** — a statement the panic-mode recovery
/// may resynchronize a broken top-level statement to. That is every top-level opener,
/// definition or directive alike: exactly [`DEFINITION_KINDS`] ∪
/// [`vocab::TOP_LEVEL_DIRECTIVES`](crate::vocab). The `is_definition_keyword` name
/// predates the directives (`map`/`foreach` arrived with ADR-0061) and is kept for
/// what it is — a name, not a claim about the set.
fn is_definition_keyword(word: &str) -> bool {
    matches!(
        word,
        "agent"
            | "service"
            | "workflow"
            | "sandbox"
            | "queue"
            | "include"
            | "runs_dir"
            | "const"
            | "map"
            | "foreach"
            | "bind"
            | "top"
            | "keys"
            | "plugin"
    )
}

/// State threaded through one file's productions: the token cursor, the current
/// block nesting depth, and the accumulating unrecognized properties.
struct Productions<'t> {
    cur: Cursor<'t>,
    /// Current block nesting depth, bounded by [`MAX_NESTING_DEPTH`].
    depth: usize,
    /// Unrecognized core-block properties recorded for the validation pass.
    unknown: Vec<UnknownProperty>,
    /// Repeated single-instance blocks recorded for the validation pass.
    duplicates: Vec<DuplicateBlock>,
    /// Wholly-absent required blocks recorded for the validation pass (D1).
    missing_required: Vec<MissingBlock>,
    /// Panic-mode recovery is active (the `parse_recovering` entry). The happy-path
    /// [`parse`] leaves this `false`, so every body loop propagates the first `Err`
    /// exactly as before; only the recovering entry accumulates.
    recovering: bool,
    /// Faults accumulated by the recovering entry, in source order (empty on the
    /// non-recovering path).
    errors: Vec<ConfigError>,
    /// Whether a fatal fault cut the scan short (recovering entry only).
    stopped_early: bool,
    /// The cascade-guard cursor: the token index of the last sync point, or `None`
    /// while no resync has happened yet. A new error is suppressed until the cursor has
    /// advanced **past** that index, killing the phantom `expected …` chain a desync
    /// would otherwise spew; with no sync point behind it there is no chain to kill, so
    /// `None` suppresses nothing.
    guard_until: Option<usize>,
}

impl<'t> Productions<'t> {
    /// Build a fresh productions state over `tokens`. `recovering` selects the
    /// panic-mode entry (accumulate) versus the first-`Err` entry (short-circuit).
    fn new(tokens: &'t [Token], recovering: bool) -> Self {
        Productions {
            cur: Cursor::new(tokens),
            depth: 0,
            unknown: Vec::new(),
            duplicates: Vec::new(),
            missing_required: Vec::new(),
            recovering,
            errors: Vec::new(),
            stopped_early: false,
            guard_until: None,
        }
    }

    /// The recovering top-level driver: parse each top-level definition, and on a
    /// fault record it, synchronize to the next definition keyword, and resume — a
    /// fatal fault instead stops the scan (the count is not exhaustive). The happy
    /// path calls the very same [`Self::parse_top_level`]; this only wraps its
    /// per-definition error handling.
    fn parse_top_level_collecting(&mut self) -> Vec<Item> {
        let mut items = Vec::new();
        loop {
            self.cur.skip_separators();
            if self.cur.peek().is_none() {
                return items;
            }
            let before = self.cur.pos();
            match self.parse_top_level_item() {
                Ok(Some(item)) => items.push(item),
                // A separator/no-op iteration produced no item.
                Ok(None) => {}
                Err(e) => {
                    if self.record_recoverable(e, before) {
                        return items; // fatal ⇒ stop the scan
                    }
                    self.synchronize_top_level();
                    self.guard_until = Some(self.cur.pos());
                    // Guarantee forward progress so a stubborn token cannot loop.
                    if self.cur.pos() == before {
                        self.cur.bump();
                    }
                }
            }
        }
    }

    /// Record a recovering fault `e` reached at cursor `before`: a **fatal** one is
    /// pushed once and returns `true` (the caller stops the scan, flag set); a
    /// **recoverable** one is pushed unless the cascade guard swallows it (no progress
    /// past the last sync point ⇒ the same desync still unwinding). Returns whether the
    /// scan must stop.
    fn record_recoverable(&mut self, e: ConfigError, before: usize) -> bool {
        if e.is_fatal() {
            self.errors.push(e);
            self.stopped_early = true;
            return true;
        }
        // Cascade guard: only emit when the parser has advanced past the last sync
        // point (or consumed at least the statement's leading token). A no-progress
        // repeat is the phantom chain of one root desync — swallow it. With no sync
        // point yet (`None`) there is no chain in flight, so nothing is swallowed:
        // the file's very first statement faults on its own account.
        if self.guard_until.is_none_or(|g| self.cur.pos() > g) || self.cur.pos() > before {
            self.errors.push(e);
        }
        false
    }

    /// Advance the cursor to the next top-level definition keyword (the top-level sync
    /// point), balancing braces so a resync lands on a real definition and not one
    /// nested inside the broken block.
    fn synchronize_top_level(&mut self) {
        let mut depth = 0usize;
        while let Some(tok) = self.cur.peek().cloned() {
            match &tok.kind {
                TokKind::LBrace => {
                    depth += 1;
                    self.cur.bump();
                }
                TokKind::RBrace => {
                    depth = depth.saturating_sub(1);
                    self.cur.bump();
                }
                TokKind::Word(w) if depth == 0 && is_definition_keyword(w) => return,
                _ => {
                    self.cur.bump();
                }
            }
        }
    }

    /// Record an unrecognized property `key` at `line` inside a `context` block,
    /// computing a near-match suggestion against `valid`, then skip its statement
    /// so parsing of the rest of the block continues.
    fn skip_unknown(&mut self, key: String, line: usize, context: &'static str, valid: &[&str]) {
        let suggestion = crate::suggest::nearest(&key, valid);
        self.unknown.push(UnknownProperty {
            key,
            line,
            context,
            suggestion,
            // Overwritten with the including file in `splice`.
            file: PathBuf::new(),
        });
        skip_statement(&mut self.cur);
    }

    /// Claim a single-instance core property's one allowed occurrence, `saw`
    /// holding the line the key was first written on.
    ///
    /// Returns `true` when this is the first occurrence — the caller then commits
    /// its parsed value — and `false` on a repeat, which keeps the first value and
    /// records a [`DuplicateBlock`] naming both lines for [`crate::validate`] to
    /// reject. The one spelling of the rule behind every fixed-key property arm in
    /// [`Self::parse_service_def`] and [`Self::parse_agent_def`].
    fn claim_key(
        &mut self,
        saw: &mut Option<usize>,
        keyword: &'static str,
        owner: &'static str,
        name: &str,
        line: usize,
    ) -> bool {
        match *saw {
            None => {
                *saw = Some(line);
                true
            }
            Some(first_line) => {
                self.record_duplicate(keyword, owner, name, first_line, line);
                false
            }
        }
    }

    /// Record a repeated single-instance property (`keyword`) in the `owner`
    /// definition `name`, keeping the first at `first_line` and reporting the
    /// repeat at `second_line`, for [`crate::validate`] to reject.
    fn record_duplicate(
        &mut self,
        keyword: &'static str,
        owner: &'static str,
        name: &str,
        first_line: usize,
        second_line: usize,
    ) {
        self.duplicates.push(DuplicateBlock {
            keyword,
            owner,
            name: name.to_string(),
            first_line,
            second_line,
            // Overwritten with the including file in `splice`.
            file: PathBuf::new(),
        });
    }

    /// Enforce that consecutive statements inside a `{ … }` block are separated by
    /// an explicit terminator (`;`, a newline, or the closing `}`; ADR-0007 §2.2).
    /// Called at the top of every in-block statement loop in place of a bare
    /// `skip_separators`: it skips any run of separators, then — for every statement
    /// but the first — rejects a new statement (a leading `Word`) that abutted the
    /// previous one with no terminator between them.
    ///
    /// All three terminators are honoured: a `;` or newline is consumed by
    /// `skip_separators` (a `true` return), and a closing `}` ending the previous
    /// statement is recognized by [`Cursor::prev_is_close_brace`] — so a
    /// block-terminated statement may be followed by another on the same line
    /// (`times 1 { break }run_cmd "x"`, ADR-0007 §2.2 / the A15 decision). Only a
    /// statement that ended on a *value* (`recurse true` ⇒ `force …`) abutting the
    /// next key with none of the three is the fault this closes.
    ///
    /// `first` tracks whether this is the block's opening iteration; the first
    /// statement needs no leading separator, so the check is skipped once and then
    /// `first` is cleared. A closing `}`, EOF, a stray `,`, or a stray `{` is not a
    /// `Word`, so each keeps its own existing diagnostic — the separator check never
    /// masks them.
    fn require_separator(&mut self, first: &mut bool) -> Result<(), ConfigError> {
        let had_sep = self.cur.skip_separators();
        if !*first
            && !had_sep
            && !self.cur.prev_is_close_brace()
            && matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::Word(_)))
        {
            return Err(ConfigError::MissingSeparator {
                line: self.cur.current_line(),
            });
        }
        *first = false;
        Ok(())
    }

    /// Parse every top-level statement in one file into an ordered item list.
    fn parse_top_level(&mut self) -> Result<Vec<Item>, ConfigError> {
        let mut items = Vec::new();
        loop {
            self.cur.skip_separators();
            if self.cur.peek().is_none() {
                return Ok(items);
            }
            if let Some(item) = self.parse_top_level_item()? {
                items.push(item);
            }
        }
    }

    /// Parse **one** top-level statement (the caller has skipped leading separators
    /// and confirmed a token remains): a definition/include/directive yields
    /// `Some(item)`, a stray separator yields `None`. The single dispatch both the
    /// first-`Err` [`Self::parse_top_level`] and the recovering
    /// [`Self::parse_top_level_collecting`] drive, so recovery reuses the exact
    /// grammar rather than a second copy.
    fn parse_top_level_item(&mut self) -> Result<Option<Item>, ConfigError> {
        let Some(tok) = self.cur.peek().cloned() else {
            return Ok(None);
        };
        match &tok.kind {
            TokKind::RBrace | TokKind::LBrace => {
                Err(ConfigError::UnexpectedBrace { line: tok.line })
            }
            // A guard operator (ADR-0053) only means something inside an `if` guard;
            // at top level it is as stray as a bare string.
            TokKind::Str(_)
            | TokKind::Prompt(_)
            | TokKind::AndAnd
            | TokKind::OrOr
            | TokKind::LParen
            | TokKind::RParen => Err(ConfigError::UnexpectedTopLevel {
                word: describe(&tok.kind),
                line: tok.line,
            }),
            // A `,` is never part of the grammar (ADR-0007 §2.1).
            TokKind::Comma => Err(ConfigError::StrayComma { line: tok.line }),
            // `skip_separators` already consumed any newline or `;`; unreachable.
            TokKind::Newline | TokKind::Semi => {
                self.cur.bump();
                Ok(None)
            }
            TokKind::Word(w) => match w.as_str() {
                "include" => self.parse_include().map(Some),
                "workflow" => {
                    self.cur.bump();
                    self.parse_workflow_def(tok.line)
                        .map(|wf| Some(Item::Workflow(wf)))
                }
                "service" => {
                    self.cur.bump();
                    self.parse_service_def(tok.line)
                        .map(|svc| Some(Item::Service(Box::new(svc))))
                }
                "agent" => {
                    self.cur.bump();
                    self.parse_agent_def(tok.line)
                        .map(|ag| Some(Item::Agent(ag)))
                }
                "sandbox" => {
                    self.cur.bump();
                    self.parse_sandbox_def(tok.line)
                        .map(|sb| Some(Item::Sandbox(sb)))
                }
                "queue" => {
                    self.cur.bump();
                    self.parse_queue_def(tok.line).map(|q| Some(Item::Queue(q)))
                }
                // `sparkline_style` was removed from the DSL (ADR-0070): the Next
                // column supersedes the Activity sparkline, so the directive has no
                // meaning and no replacement key. Bump past the keyword before
                // returning so the recovering parser sees forward progress and
                // records the fault (an un-bumped `Err` is swallowed by its
                // no-progress cascade guard); the leftover value token is then
                // skipped by the resync to the next definition.
                "sparkline_style" => {
                    self.cur.bump();
                    Err(ConfigError::RemovedDirective {
                        word: "sparkline_style".to_string(),
                        line: tok.line,
                    })
                }
                // The `runs_dir <path>` process-global root, a one-keyword,
                // one-scalar directive. The value is read verbatim
                // (bare or quoted) and left literal here — an `@{HOME}` reference is
                // resolved by the post-merge substitution pass, like a `work_dir` — so
                // only a *missing* operand faults, as `UnexpectedTopLevel`.
                "runs_dir" => {
                    self.cur.bump();
                    match read_opt_value(&mut self.cur) {
                        Some(value) => Ok(Some(Item::RunsDir(RunsDirSetting {
                            value,
                            line: tok.line,
                        }))),
                        None => Err(ConfigError::UnexpectedTopLevel {
                            word: "runs_dir".to_string(),
                            line: tok.line,
                        }),
                    }
                }
                // A top-level `const NAME value…` directive (ADR-0051): the name,
                // then the same `value := atom+` run any RHS reads. Zero value
                // atoms is a `ConstMissingValue` fault (the analogue of a bare
                // `runs_dir`). References inside `atoms` are left literal
                // and resolved by the post-merge pass ([`crate::consts`]).
                "const" => {
                    self.cur.bump();
                    let DefName { name, namespace } = expect_def_name(&mut self.cur, tok.line)?;
                    let atoms = self.read_atoms()?;
                    if atoms.is_empty() {
                        return Err(ConfigError::ConstMissingValue {
                            name,
                            line: tok.line,
                        });
                    }
                    Ok(Some(Item::Const(RawConst {
                        name,
                        namespace,
                        atoms,
                        line: tok.line,
                    })))
                }
                // A top-level `map NAME { <key> <atom>… }` directive (ADR-0061 §2):
                // the name (bare or quoted, slice 1), a required `{ }` body, then
                // one entry per line read through the same `value := atom+` reader
                // any RHS uses. The map-intrinsic static faults — empty map, bare-key
                // entry, duplicate key — are raised in the body/arm here (the const
                // analogue of `ConstMissingValue`); the cross-file duplicate-*name*
                // check is post-merge in [`crate::validate`], like `DuplicateConst`.
                "map" => {
                    self.cur.bump();
                    let DefName { name, namespace } = expect_def_name(&mut self.cur, tok.line)?;
                    let open = expect_open_brace(&mut self.cur, tok.line)?;
                    let entries = self.parse_map_body(&name, open)?;
                    if entries.is_empty() {
                        return Err(ConfigError::MapEmpty {
                            name,
                            line: tok.line,
                        });
                    }
                    Ok(Some(Item::Map(RawMap {
                        name,
                        namespace,
                        entries,
                        line: tok.line,
                        // Assigned from the shared directive counter at splice.
                        order: 0,
                    })))
                }
                // A top-level `foreach k v… in NAME { <definitions> }` directive
                // (ADR-0061 §4): the loop-variable header (bare words up to the soft
                // keyword `in`, then the map name), a required `{ }` body of
                // definitions only. The header-shape fault (`in` missing) and the
                // body-shape fault (a non-definition lead) are raised in the reader
                // below; every map-dependent fault (undefined map, arity, shadowing,
                // used-before-declared) is the loop pass's ([`crate::loops`]), which
                // expands the un-stamped body once per map entry.
                "foreach" => {
                    self.cur.bump();
                    let (vars, map) = self.parse_foreach_header(tok.line)?;
                    let open = expect_open_brace(&mut self.cur, tok.line)?;
                    let body = self.parse_foreach_body(open)?;
                    Ok(Some(Item::ForEach(RawForEach {
                        vars,
                        map,
                        body,
                        line: tok.line,
                        // Assigned from the shared directive counter at splice.
                        order: 0,
                    })))
                }
                // The host `bind { … }` and client `top { … }` blocks (ADR-0060):
                // a keyword taking a required `{ }` settings body, parsed by the same
                // uniform settings grammar a `sandbox`/`trigger` uses into a generic
                // [`SettingsTree`]. Config-core recognizes no key inside — `listen`/
                // `password`/`endpoint` are read by the wiring layer — so an empty
                // block is well-formed and any key parses. A missing `{` faults
                // through `expect_open_brace` as the existing shape fault.
                // The one key config-core *does* peek at inside a `bind` body: the bare-word
                // `password none` opt-out (ADR-0060 §6 amendment). It is a parse-time
                // decision on token kind — so a quoted `"none"` or an `@`-reference
                // stays a literal password and the wiring layer's fail-closed rule is
                // untouched for every other shape.
                "bind" => {
                    self.cur.bump();
                    let open = expect_open_brace(&mut self.cur, tok.line)?;
                    let (settings, password_none) =
                        self.parse_settings_block_sentinel(open, Some(BIND_PASSWORD_SENTINEL))?;
                    Ok(Some(Item::Bind(BindSetting {
                        settings,
                        password_none,
                        line: tok.line,
                    })))
                }
                "top" => {
                    self.cur.bump();
                    let open = expect_open_brace(&mut self.cur, tok.line)?;
                    let settings = self.parse_settings_block(open)?;
                    Ok(Some(Item::Top(TopSetting {
                        settings,
                        line: tok.line,
                    })))
                }
                // The `plugin NAME { … }` block (ADR-0082 §1): the settings one
                // installed companion plugin is configured with. A name plus a
                // required `{ }` body, read by the same uniform settings grammar a
                // `sandbox`/`bind` body is. Config-core recognizes **no** key inside
                // — the vocabulary is the plugin's own, declared in its manifest —
                // and knows nothing about what is installed, so an empty block is
                // well-formed and any key parses; the app layer resolves the name and
                // judges the keys. A `plugin { … }` faults as `UnexpectedBrace` and a
                // bodyless `plugin NAME` through `expect_open_brace`, both from the
                // shared cursor helpers.
                "plugin" => {
                    self.cur.bump();
                    self.parse_plugin_def(tok.line)
                        .map(|pb| Some(Item::Plugin(pb)))
                }
                // The `keys { … }` block (keybindings slice 1): a keyword taking a
                // required `{ }` settings body, parsed by the same uniform settings
                // grammar as `bind`/`top`. The grammar recognizes no scope/action key
                // inside — every semantic check is deferred to [`crate::keymap`] at
                // `validate` — so any well-formed block parses here.
                "keys" => {
                    self.cur.bump();
                    let open = expect_open_brace(&mut self.cur, tok.line)?;
                    let settings = self.parse_settings_block(open)?;
                    Ok(Some(Item::Keys(KeysSetting {
                        settings,
                        line: tok.line,
                    })))
                }
                _ => Err(unknown_top_level(&self.cur, &tok)),
            },
        }
    }

    /// Recognize an `include target` directive, returning it as a deferred
    /// target. The operand is a quoted string *or* a bare word (like the path
    /// verbs); the grammar does *not* read the referenced file.
    fn parse_include(&mut self) -> Result<Item, ConfigError> {
        let include_tok = self.cur.bump().cloned();
        let line = include_tok.map_or(0, |t| t.line);
        let target = read_value(&mut self.cur);
        Ok(Item::Include { target, line })
    }

    fn parse_workflow_def(&mut self, line: usize) -> Result<Workflow, ConfigError> {
        let DefName { name, namespace } = expect_def_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        let owner = format!("workflow `{name}`");
        let steps = self.parse_steps(open, &owner)?;
        Ok(Workflow {
            name,
            namespace,
            line,
            steps,
        })
    }

    /// Parse a `service NAME { … }` body into a [`RawService`], every
    /// [`SERVICE_KEYS`] entry lowered into a typed field.
    ///
    /// Each key is **single-instance**: the first occurrence wins and every repeat
    /// is recorded through [`Self::claim_key`] as a [`DuplicateBlock`] for
    /// `validate` to reject. A repeat's operand is still read and shape-checked
    /// first — the tokens have to be consumed to keep parsing, and a statement whose
    /// value never parsed reports the bad value rather than the duplicate.
    fn parse_service_def(&mut self, line: usize) -> Result<RawService, ConfigError> {
        let DefName { name, namespace } = expect_def_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        // The construct descriptor an `UnknownStep` in any lifecycle body reports.
        let owner = format!("service `{name}`");

        let mut root = PathBuf::from(".");
        let mut trigger: Option<Trigger> = None;
        let mut env: Vec<EnvBinding> = Vec::new();
        let mut init: Vec<Step> = Vec::new();
        let mut on_trigger: Vec<Step> = Vec::new();
        let mut cleanup: Vec<Step> = Vec::new();
        // ADR-0043: absent ⇒ `true`, byte-for-byte today's always-armed service.
        let mut autostart = true;
        // absent ⇒ `true`, byte-for-byte today's always-persisted run dir.
        let mut persist_runs = true;
        // The one service bool that defaults **off**: absent ⇒ `false`, byte-for-byte
        // today's service, whose faulted runs are cosmetic and whose next run comes
        // anyway.
        let mut stop_on_error = false;
        // ADR-0047: absent ⇒ `Fixed(1)`, a single service with no `.<i>` suffix.
        let mut instances = RawInstances::Fixed(1);
        // ADR-0015 §2: the whole-service `sandbox NAME` sugar; absent ⇒ `None`.
        let mut sandbox: Option<String> = None;
        // The whole-service `queue NAME` lane; absent ⇒ `None`. Parsed exactly like
        // `sandbox` above.
        let mut queue: Option<String> = None;
        // The level named in the lane reference's optional `{ priority … }` bag. A flat
        // field beside the name rather than a struct, so the two raw-lane walkers
        // (`consts`'s `@CONST` substitution and `loops`' `foreach` clone) keep reading
        // `queue` as the plain name it has always been. Inert while `queue` is `None`.
        let mut queue_priority = QueuePriority::default();
        // The optional `icon STRING` — the service's `afkd top` icon; absent ⇒ `None`,
        // which lowering defaults to 🔹.
        let mut icon: Option<String> = None;
        // The optional `description STRING` — the service's own sentence; absent ⇒
        // `None`, which lowering defaults to the empty string (no `About` band).
        let mut description: Option<String> = None;

        // The claim flags: one per single-instance service key, each holding the line
        // its key was first written on. `claim_key` reads them to keep the first
        // occurrence and record every repeat as a `DuplicateBlock`; three carry a
        // second duty besides — `saw_work_dir` feeds `work_dir_line` (so `validate`
        // can tell a declared `work_dir "."` from an absent key), `saw_queue` feeds
        // `queue_line`, and `saw_run` feeds the missing-`run` required-block check
        // below. `trigger` keeps its own flag: it records against the parsed
        // trigger's line, not the key's.
        let mut saw_work_dir: Option<usize> = None;
        let mut saw_run: Option<usize> = None;
        let mut saw_init: Option<usize> = None;
        let mut saw_cleanup: Option<usize> = None;
        let mut saw_env: Option<usize> = None;
        let mut saw_autostart: Option<usize> = None;
        let mut saw_persist_runs: Option<usize> = None;
        let mut saw_stop_on_error: Option<usize> = None;
        let mut saw_sandbox: Option<usize> = None;
        let mut saw_queue: Option<usize> = None;
        let mut saw_instances: Option<usize> = None;
        let mut saw_icon: Option<usize> = None;
        let mut saw_description: Option<usize> = None;

        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                TokKind::Word(w) => match w.as_str() {
                    // The working location.
                    "work_dir" => {
                        self.cur.bump();
                        let value = read_value(&mut self.cur);
                        if self.claim_key(&mut saw_work_dir, "work_dir", "service", &name, tok.line)
                        {
                            root = PathBuf::from(value);
                        }
                    }
                    "trigger" => {
                        self.cur.bump();
                        let parsed = self.parse_trigger()?;
                        // A **braceless** trigger (`trigger none`) ends on the kind word,
                        // not a `}`. Its statement is complete and unambiguous — one word,
                        // no value-list to run together with a following key — so let the
                        // next service key compose with no separator, exactly as the
                        // block-terminated `trigger KIND { }` already does via
                        // `prev_is_close_brace`. Reset `first` so the next
                        // `require_separator` skips its check for this one statement (and
                        // only this one — a value-terminated statement stays guarded).
                        if !self.cur.prev_is_close_brace() {
                            first = true;
                        }
                        match &trigger {
                            None => trigger = Some(parsed),
                            // A second trigger is parse-recoverable: keep the
                            // first and record the duplicate rather than silently
                            // overwriting it.
                            Some(first) => self.record_duplicate(
                                "trigger",
                                "service",
                                &name,
                                first.line,
                                parsed.line,
                            ),
                        }
                    }
                    // The lifecycle trio (ADR-0012 §2): each reads a trailing
                    // `{ body }` via `parse_steps`, the exact step-body grammar.
                    // The per-run body is `run`; `init`/`cleanup` are once-per-lifetime.
                    // A repeat's body is still parsed — so a malformed step inside it
                    // surfaces its own fault — and then discarded by `claim_key`, which
                    // keeps the first block and records the duplicate.
                    "run" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        let steps = self.parse_steps(open, &owner)?;
                        if self.claim_key(&mut saw_run, "run", "service", &name, tok.line) {
                            on_trigger = steps;
                        }
                    }
                    "init" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        let steps = self.parse_steps(open, &owner)?;
                        if self.claim_key(&mut saw_init, "init", "service", &name, tok.line) {
                            init = steps;
                        }
                    }
                    "cleanup" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        let steps = self.parse_steps(open, &owner)?;
                        if self.claim_key(&mut saw_cleanup, "cleanup", "service", &name, tok.line) {
                            cleanup = steps;
                        }
                    }
                    // The service-level `env { … }` baseline (ADR-0023): a binding
                    // block (literals + `pass` passthroughs), not the vendor-blind
                    // settings tree. Single-instance like every other core property —
                    // a second block would silently delete the first block's bindings,
                    // so it is a duplicate fault; the way to add bindings is more lines
                    // inside the one block.
                    "env" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        let bindings = self.parse_env_bindings(open)?;
                        if self.claim_key(&mut saw_env, "env", "service", &name, tok.line) {
                            env = bindings;
                        }
                    }
                    // ADR-0043: the boot-arming flag, a boolean read through the
                    // shared `parse_bool`. The value is read via `read_opt_value`, so
                    // a bare or quoted value is accepted; a truly-absent operand
                    // (newline/`;`/`}`/EOF) yields `None` and is rejected the same way
                    // a non-bool value is — a hard `InvalidServiceProp`, matching the
                    // step-level bool idiom (`detached`/`force`).
                    "autostart" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        match raw.as_deref().and_then(crate::settings::parse_bool) {
                            Some(b) => {
                                if self.claim_key(
                                    &mut saw_autostart,
                                    "autostart",
                                    "service",
                                    &name,
                                    tok.line,
                                ) {
                                    autostart = b;
                                }
                            }
                            None => {
                                return Err(ConfigError::InvalidServiceProp {
                                    prop: "autostart",
                                    value: raw.unwrap_or_default(),
                                    line: tok.line,
                                })
                            }
                        }
                    }
                    // A per-run-dir retention flag, read through the shared
                    // `parse_bool` exactly like `autostart` above: a bare or quoted
                    // value is accepted, a truly-absent operand is a hard
                    // `InvalidServiceProp`.
                    "persist_runs" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        match raw.as_deref().and_then(crate::settings::parse_bool) {
                            Some(b) => {
                                if self.claim_key(
                                    &mut saw_persist_runs,
                                    "persist_runs",
                                    "service",
                                    &name,
                                    tok.line,
                                ) {
                                    persist_runs = b;
                                }
                            }
                            None => {
                                return Err(ConfigError::InvalidServiceProp {
                                    prop: "persist_runs",
                                    value: raw.unwrap_or_default(),
                                    line: tok.line,
                                })
                            }
                        }
                    }
                    // A per-service run-fault policy flag, read through the shared
                    // `parse_bool` exactly like `autostart` above: a bare or quoted
                    // value is accepted, a truly-absent operand is a hard
                    // `InvalidServiceProp`.
                    "stop_on_error" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        match raw.as_deref().and_then(crate::settings::parse_bool) {
                            Some(b) => {
                                if self.claim_key(
                                    &mut saw_stop_on_error,
                                    "stop_on_error",
                                    "service",
                                    &name,
                                    tok.line,
                                ) {
                                    stop_on_error = b;
                                }
                            }
                            None => {
                                return Err(ConfigError::InvalidServiceProp {
                                    prop: "stop_on_error",
                                    value: raw.unwrap_or_default(),
                                    line: tok.line,
                                })
                            }
                        }
                    }
                    // ADR-0015 §2: the whole-service `sandbox NAME` sugar — a NAME
                    // read through `read_opt_value`, so a bare or quoted value is
                    // accepted; only a truly-absent operand (newline/`;`/`}`/EOF)
                    // yields `None` and is rejected — a hard `InvalidServiceProp`,
                    // matching the `autostart` scalar idiom.
                    "sandbox" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        let Some(value) = raw else {
                            return Err(ConfigError::InvalidServiceProp {
                                prop: "sandbox",
                                value: String::new(),
                                line: tok.line,
                            });
                        };
                        if self.claim_key(&mut saw_sandbox, "sandbox", "service", &name, tok.line) {
                            sandbox = Some(value);
                        }
                    }
                    // The whole-service `queue NAME { … }?` lane reference — a NAME read
                    // through `read_opt_value` exactly as the `sandbox` arm above reads
                    // its operand, with the same absent-operand `InvalidServiceProp`,
                    // then an **optional same-line** prop bag carrying the level. The
                    // name is resolved against the declared queues by `validate`, which
                    // stamps the canonical qualified name back onto the lowered service.
                    "queue" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        let Some(value) = raw else {
                            return Err(ConfigError::InvalidServiceProp {
                                prop: "queue",
                                value: String::new(),
                                line: tok.line,
                            });
                        };
                        // The `{` must open on the **same line** as the name, the
                        // `run_cmd`/`run_agent`/lifecycle-verb rule verbatim (a `Newline`
                        // token intervenes otherwise), so a brace on the next line is
                        // still the service body loop's `UnexpectedBrace`.
                        let priority =
                            if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
                                let open = self.cur.bump().map_or(tok.line, |t| t.line);
                                self.parse_queue_props(open)?
                            } else {
                                QueuePriority::default()
                            };
                        if self.claim_key(&mut saw_queue, "queue", "service", &name, tok.line) {
                            queue = Some(value);
                            queue_priority = priority;
                        }
                    }
                    // The whole-service `icon STRING` — a value read through
                    // `read_opt_value`, so a bare or quoted operand is accepted; only a
                    // truly-absent operand (newline/`;`/`}`/EOF) yields `None` and is
                    // rejected as a hard `InvalidServiceProp`, mirroring the `sandbox` arm
                    // above. The value's shape (width, control chars) is `validate`'s job.
                    "icon" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        let Some(value) = raw else {
                            return Err(ConfigError::InvalidServiceProp {
                                prop: "icon",
                                value: String::new(),
                                line: tok.line,
                            });
                        };
                        if self.claim_key(&mut saw_icon, "icon", "service", &name, tok.line) {
                            icon = Some(value);
                        }
                    }
                    // The whole-service `description STRING` — the `icon` arm's shape
                    // exactly. `read_opt_value` consumes one token, so a description with
                    // spaces is quoted; an unquoted multi-word one binds its first word
                    // and leaves the rest to `skip_unknown` as unknown service
                    // properties, the shared scalar-key behaviour. The value's shape
                    // (length, control chars) is `validate`'s job.
                    "description" => {
                        self.cur.bump();
                        let Some(value) = read_opt_value(&mut self.cur) else {
                            return Err(ConfigError::InvalidServiceProp {
                                prop: "description",
                                value: String::new(),
                                line: tok.line,
                            });
                        };
                        if self.claim_key(
                            &mut saw_description,
                            "description",
                            "service",
                            &name,
                            tok.line,
                        ) {
                            description = Some(value);
                        }
                    }
                    // ADR-0047: the instance sizing — the word `auto`, or a whole
                    // number — read through `read_opt_value` (a bare or quoted value is
                    // accepted). A truly-absent operand (newline/`;`/`}`/EOF) yields
                    // `None`, and any other non-numeric operand fails the `usize` parse
                    // — both are the hard `InvalidInstances` fault, mirroring the
                    // `autostart` scalar idiom. Only the shape is enforced here; the
                    // `1..=MAX` range is `validate`'s job (ADR-0047 decision #6).
                    // `auto` takes no number: a trailing operand (`instances auto 5`)
                    // is left on the unknown-property path, a fault under strict-prop.
                    "instances" => {
                        self.cur.bump();
                        let raw = read_opt_value(&mut self.cur);
                        let parsed = match raw.as_deref() {
                            Some("auto") => RawInstances::Auto,
                            other => match other.and_then(|v| v.parse::<usize>().ok()) {
                                Some(n) => RawInstances::Fixed(n),
                                None => {
                                    return Err(ConfigError::InvalidInstances {
                                        value: raw.unwrap_or_default(),
                                        line: tok.line,
                                    })
                                }
                            },
                        };
                        if self.claim_key(
                            &mut saw_instances,
                            "instances",
                            "service",
                            &name,
                            tok.line,
                        ) {
                            instances = parsed;
                        }
                    }
                    other => {
                        let key = other.to_string();
                        self.cur.bump();
                        self.skip_unknown(key, tok.line, "service", SERVICE_KEYS);
                    }
                },
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }

        // D1: a service with **no** `run` body written at all is missing its required
        // run block. An empty-but-written `run { }` sets `saw_run`, so this fires only
        // for a wholly-absent block.
        if saw_run.is_none() {
            self.missing_required.push(MissingBlock {
                owner: "service",
                name: name.clone(),
                block: "run",
                line,
                // Overwritten with the including file in `splice`.
                file: PathBuf::new(),
            });
        }

        Ok(RawService {
            name,
            namespace,
            line,
            // Overwritten with the including file in `splice`.
            file: PathBuf::new(),
            root,
            // The line the `work_dir` key was written on — `None` iff it was absent.
            work_dir_line: saw_work_dir,
            trigger,
            autostart,
            persist_runs,
            stop_on_error,
            instances,
            env,
            sandbox,
            queue,
            queue_priority,
            // The line the `queue` key was written on — `None` iff it was absent.
            queue_line: saw_queue,
            icon,
            description,
            init,
            on_trigger,
            cleanup,
            // Stamped with the merged order in `stamp_definition` at splice.
            order: 0,
        })
    }

    /// Parse a top-level `sandbox NAME { <generic settings> }` into a vendor-blind
    /// [`Sandbox`] (ADR-0008 §3).
    ///
    /// The body parses by the **same uniform settings grammar** as a `trigger`/
    /// `worker` body, into a generic [`SettingsTree`]: the core recognizes no
    /// policy key. Whether `network`/`read_only`/`read_write` are meaningful is the
    /// `afkd-sandbox` policy algebra's decision (ADR-0011 §6), not the grammar's.
    fn parse_sandbox_def(&mut self, line: usize) -> Result<Sandbox, ConfigError> {
        // DECIDE B31: an empty `sandbox NAME { }` is valid and yields an empty
        // policy tree — the uniform settings grammar accepts a zero-entry block, so
        // an empty policy is a well-formed (permissive) sandbox, not a fault. What
        // an empty policy *means* is the `afkd-sandbox` algebra's decision, not the
        // grammar's.
        let DefName { name, namespace } = expect_def_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        let policy = self.parse_settings_block(open)?;
        // `file` is stamped with the including file's path at splice (the only place
        // file identity is available), like `UnknownProperty::file`.
        Ok(Sandbox {
            name,
            namespace,
            line,
            file: PathBuf::new(),
            policy,
            // Stamped with the merged order in `stamp_definition` at splice.
            order: 0,
        })
    }

    /// Parse a top-level `plugin NAME { <generic settings> }` into a vendor-blind
    /// [`PluginBlock`] (ADR-0082 §1).
    ///
    /// The body parses by the **same uniform settings grammar** a `sandbox`/`trigger`
    /// body does, into a generic [`SettingsTree`]: the core recognizes no key, because
    /// the vocabulary belongs to the plugin and is declared in its manifest's
    /// `[config]` table. An empty block is therefore well-formed — it is exactly what
    /// a companion declaring no settings takes.
    ///
    /// The **name is opaque**: whatever the plugins tier accepts is what may be named
    /// here. A scoped `@scope/leaf` needs nothing from this production — neither `@`
    /// nor `/` is a token boundary, so it arrives as one `Word` — and a quoted name
    /// comes free through `read_name`.
    fn parse_plugin_def(&mut self, line: usize) -> Result<PluginBlock, ConfigError> {
        let DefName { name, namespace } = expect_def_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        let settings = self.parse_settings_block(open)?;
        // `file` is stamped with the including file's path at splice, like a sandbox's.
        Ok(PluginBlock {
            name,
            namespace,
            line,
            file: PathBuf::new(),
            settings,
            // Stamped with the merged order in `stamp_definition` at splice.
            order: 0,
        })
    }

    /// Parse a top-level `queue NAME`, or `queue NAME { parallelism N }`, into a
    /// [`Queue`] — the one definition kind whose body is **optional**.
    ///
    /// A bodyless declaration — and an empty block — is a lane of parallelism 1, which is
    /// what a queue has always meant. The block is looked for **without skipping
    /// separators**: only a `{` in the same statement is this lane's body, so a `{` on the
    /// next line stays a top-level brace and the ordinary top-level recovery words it.
    fn parse_queue_def(&mut self, line: usize) -> Result<Queue, ConfigError> {
        let DefName { name, namespace } = expect_def_name(&mut self.cur, line)?;
        let parallelism = match self.cur.peek().cloned() {
            Some(Token {
                kind: TokKind::LBrace,
                line: brace,
            }) => {
                self.cur.bump();
                // An empty block is a lane of parallelism 1, exactly as a bodyless
                // declaration is — the key is optional *here* (unlike in an
                // `afkd_queue` step's bag, where it is the whole point).
                self.parse_queue_def_props(&name, brace)?.unwrap_or(1)
            }
            _ => 1,
        };
        // `file` is stamped with the including file's path at splice, like a `Sandbox`'s.
        Ok(Queue {
            name,
            namespace,
            parallelism,
            line,
            file: PathBuf::new(),
            // Stamped with the merged order in `stamp_definition` at splice.
            order: 0,
        })
    }

    /// Parse a lane's `{ parallelism N }` bag, given the line of its already-consumed
    /// opening brace, and return the width it declared — `None` when the bag named no
    /// `parallelism` at all.
    ///
    /// One production for the two bags that carry a width, so the `skip_unknown`
    /// did-you-mean and the shape fault have one spelling: a `queue NAME { … }`
    /// declaration, where an absent key means the default 1, and an
    /// [`Step::AfkdQueue`] step's bag, where it is a load fault. Which of the two
    /// "absent" means is the caller's to decide, which is why the width comes back
    /// as an `Option` rather than pre-defaulted.
    ///
    /// The [`Self::parse_queue_props`] shape with one typed prop: a
    /// [`Self::require_separator`] loop, `RBrace` returns, EOF is an
    /// [`ConfigError::UnclosedBlock`], and an undeclared key takes the lenient
    /// record-then-reject path ([`Self::skip_unknown`]) so it surfaces as an
    /// [`ConfigError::UnknownProperty`] with a did-you-mean hint at validate time.
    ///
    /// **Shape here, range at validate**, mirroring `instances`: the value is read
    /// bare-or-quoted through [`read_opt_value`] and parsed as a `usize`, so an absent or
    /// non-numeric operand is an [`ConfigError::InvalidQueueParallelism`] carrying the raw
    /// text and the key's own line, while `0..=MAX_QUEUE_PARALLELISM` is
    /// [`crate::validate`]'s job — where the fault can cite the declaration the operator
    /// edits rather than the prop.
    ///
    /// DECIDE G76 (typed-prop half): a repeated `parallelism` is **last-wins**, exactly as
    /// a repeated `priority` on the reference bag is.
    fn parse_queue_def_props(
        &mut self,
        name: &str,
        open: usize,
    ) -> Result<Option<usize>, ConfigError> {
        let mut parallelism = None;
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(parallelism);
                }
                TokKind::Word(w) if w == "parallelism" => {
                    self.cur.bump();
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(|v| v.parse::<usize>().ok()) {
                        Some(n) => parallelism = Some(n),
                        None => {
                            return Err(ConfigError::InvalidQueueParallelism {
                                name: name.to_string(),
                                value: raw.unwrap_or_default(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    self.cur.bump();
                    self.skip_unknown(key, tok.line, "queue", QUEUE_DEF_KEYS);
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
    }

    /// Parse an `afkd_queue <lane> { parallelism <n> }` step (ADR-0052 §11): a lane
    /// operand plus the lane declaration's own bag, so a width is written the same way
    /// whether it is declared or set.
    ///
    /// Parse stays purely structural (§8) — the operand is a name and the width is a
    /// number here; that the lane is *declared*, and that the width is in
    /// `0..=MAX_QUEUE_PARALLELISM`, are registry-aware rules [`crate::validate`] owns.
    ///
    /// The bag is **required** and **same-line**, the `run_agent`/`run_cmd` rule
    /// verbatim: a step has nowhere to print a number to, so a bare `afkd_queue build`
    /// is a read form that could not mean anything — and a `{` on the next line is the
    /// next statement's brace, not this lane's bag. A bag naming no `parallelism`
    /// (`afkd_queue build { }`) is the same fault, reported as the empty value
    /// [`ConfigError::InvalidQueueParallelism`] already documents, at the keyword's line.
    fn parse_afkd_queue(&mut self, line: usize) -> Result<Step, ConfigError> {
        let queue = expect_name(&mut self.cur, line)?;
        let parallelism = match self.cur.peek().map(|t| &t.kind) {
            Some(TokKind::LBrace) => {
                let open = self.cur.bump().map_or(line, |t| t.line);
                self.parse_queue_def_props(&queue, open)?
            }
            _ => None,
        };
        match parallelism {
            Some(parallelism) => Ok(Step::AfkdQueue {
                queue,
                parallelism,
                line,
            }),
            None => Err(ConfigError::InvalidQueueParallelism {
                name: queue,
                value: String::new(),
                line,
            }),
        }
    }

    /// Parse a `trigger <kind> { <generic settings> }` into a vendor-blind
    /// [`Trigger`] shell. Any `<kind>` word is accepted; whether a provider
    /// serves it is decided by the wiring layer, not the grammar (ADR-0006 §6). The
    /// one translation is v1's `none`, which loads as the registry's `manual` kind.
    fn parse_trigger(&mut self) -> Result<Trigger, ConfigError> {
        let (kind, line) = match self.cur.peek().cloned() {
            Some(Token {
                kind: TokKind::Word(w),
                line,
            }) => {
                self.cur.bump();
                // v1 spells the trigger that never fires on its own `none` (lang-v2
                // §20.2); the registry calls it `manual`.
                let kind = if w == "none" { "manual".to_string() } else { w };
                (kind, line)
            }
            Some(t) => return Err(ConfigError::UnexpectedBrace { line: t.line }),
            None => {
                return Err(ConfigError::UnexpectedTopLevel {
                    word: "trigger".into(),
                    line: 0,
                })
            }
        };
        // DECIDE B32: an empty `trigger KIND { }` parses to an empty settings tree.
        // The grammar is vendor-blind, so at parse time empty settings are always
        // well-formed; whether a given provider *requires* a key (e.g. `interval`'s
        // `every`) is that provider's later validation, not a parse concern.
        //
        // The `{ }` block is **optional** (v1's `trigger none`, the `manual` kind, takes no
        // settings, so a bare `trigger none` is legal): if the next token opens a block,
        // parse it; otherwise the trigger has an empty settings tree and the statement
        // terminates by the normal separator/`}`/newline rule. Mirrors
        // `parse_worker_block`'s optional-block idiom. Vendor-blind: a bare
        // `trigger interval` etc. also becomes legal, falling
        // back to that provider's defaults / its own required-setting validation — the
        // same "an empty block is valid" stance the braced form already takes.
        let settings = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
            self.consume_block(line)?
        } else {
            SettingsTree::default()
        };
        Ok(Trigger {
            kind,
            line,
            settings,
        })
    }

    /// Parse an `agent <name> { … }` into a vendor-blind [`Agent`] shell.
    ///
    /// The agent level is a **fixed-key core block** with `AGENT_KEYS = {timeout,
    /// worker}`, isomorphic to a service's `{work_dir, trigger,
    /// run, …}`:
    ///
    /// - `timeout <duration>` → the typed, core-guaranteed [`Agent::timeout`]
    ///   (default 1h); never a setting.
    /// - `worker [<kind>] { <generic settings> }` → the launcher kind (the
    ///   optional leading word; absent ⇒ empty, the app's default later) and the
    ///   nested settings block, parsed by the same uniform settings grammar as a
    ///   trigger body and stored as [`Agent::settings`]. The kind word and the
    ///   block are each optional (`worker test-worker { … }` / `worker { … }` /
    ///   `worker`), mirroring the optional-leading-token idiom of `times`/
    ///   `worktree`. A second `worker` is recorded as a
    ///   duplicate (§3.4).
    /// - any other key → a recorded unknown property, **not** folded into
    ///   settings (the vendor-blind tree lives only inside the `worker` block).
    fn parse_agent_def(&mut self, line: usize) -> Result<Agent, ConfigError> {
        let DefName { name, namespace } = expect_def_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;

        let mut worker_kind = String::new();
        let mut timeout = Duration::from_secs(3600);
        let mut skills: Vec<String> = Vec::new();
        let mut settings = SettingsTree::default();
        let mut worker_line: Option<usize> = None;
        // The claim flag for the agent's one scalar property (see `claim_key`);
        // `worker` keeps its own `worker_line`, which doubles as the missing-block
        // flag below.
        let mut saw_timeout: Option<usize> = None;

        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    let kline = tok.line;
                    self.cur.bump();
                    match key.as_str() {
                        "timeout" => {
                            let value = read_opt_value(&mut self.cur)
                                .as_deref()
                                .and_then(parse_duration)
                                .unwrap_or(Duration::from_secs(3600));
                            if self.claim_key(&mut saw_timeout, "timeout", "agent", &name, kline) {
                                timeout = value;
                            }
                        }
                        "worker" => {
                            let (kind, mut block) = self.parse_worker_block(kline)?;
                            match worker_line {
                                None => {
                                    worker_kind = kind;
                                    // Promote the generic `skills` list out of the
                                    // opaque worker settings into the typed core
                                    // field (ADR-0017 §3), exactly as `timeout` is
                                    // a typed field and never a setting. The vendor
                                    // settings tree no longer carries `skills`.
                                    skills = block.take_list("skills");
                                    settings = block;
                                    worker_line = Some(kline);
                                }
                                // Keep the first worker block; record the repeat
                                // rather than overwrite.
                                Some(first) => {
                                    self.record_duplicate("worker", "agent", &name, first, kline)
                                }
                            }
                        }
                        // Any other agent-level key is outside the core key set:
                        // recorded for validation, never folded into settings.
                        _ => self.skip_unknown(key, kline, "agent", AGENT_KEYS),
                    }
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
        // D1: an agent with **no** `worker` block written at all is missing its
        // required worker block. A bare `worker` / empty `worker { }` set
        // `worker_line`, so this fires only for a wholly-absent block.
        if worker_line.is_none() {
            self.missing_required.push(MissingBlock {
                owner: "agent",
                name: name.clone(),
                block: "worker",
                line,
                // Overwritten with the including file in `splice`.
                file: PathBuf::new(),
            });
        }

        Ok(Agent {
            name,
            namespace,
            line,
            worker_kind,
            timeout,
            skills,
            settings,
            plugin_settings: Vec::new(),
        })
    }

    /// Parse the tail of a `worker` statement: an optional bare-or-quoted kind
    /// followed by an optional `{ … }` settings block. Returns the kind (empty
    /// when omitted) and the block's settings (empty when no block is written).
    ///
    /// The kind is read through `read_opt_value`, so `worker "claude" { … }`
    /// consumes the quoted kind and then reads the block (a `{`/newline still
    /// yields `None` → an empty kind), where a bare-only reader would have left the
    /// `Str` dangling and misparsed the block.
    ///
    /// The block, when present, must open on the same line as `worker` (a newline
    /// ends a block-less `worker` statement), so a bare `worker` and a following
    /// agent key never get mistaken for one statement.
    fn parse_worker_block(&mut self, line: usize) -> Result<(String, SettingsTree), ConfigError> {
        let kind = read_opt_value(&mut self.cur).unwrap_or_default();
        let settings = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
            self.consume_block(line)?
        } else {
            SettingsTree::default()
        };
        Ok((kind, settings))
    }

    /// Parse a generic settings block, given the line of its already-consumed
    /// opening brace. The one uniform shape the core knows for an agent/trigger
    /// body: `block := '{' entry* '}'` with `entry := KEY value? block?` (ADR-0007
    /// §2/§6), the value and the block read as independent parts. Tracks nesting
    /// depth so deeply nested blocks fault cleanly instead of overflowing the
    /// stack.
    fn parse_settings_block(&mut self, open: usize) -> Result<SettingsTree, ConfigError> {
        self.parse_settings_block_sentinel(open, None)
            .map(|(settings, _)| settings)
    }

    /// [`Self::parse_settings_block`], with an optional bare-word `sentinel` the
    /// block's **top level** may carry: a `(key, word)` pair whose entry — written as
    /// exactly `KEY WORD` and nothing else — is consumed without pushing an entry, and
    /// reported as the `true` half of the return. Only `bind` opts in (with
    /// [`BIND_PASSWORD_SENTINEL`]); every other caller passes `None` and the entry
    /// loop is byte-for-byte today's. Because the recursion into a nested block runs
    /// through [`Self::parse_settings_value`] → [`Self::parse_settings_block`], the
    /// sentinel never leaks into a sub-block.
    fn parse_settings_block_sentinel(
        &mut self,
        open: usize,
        sentinel: Option<(&str, &str)>,
    ) -> Result<(SettingsTree, bool), ConfigError> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            self.depth -= 1;
            return Err(ConfigError::NestingTooDeep {
                line: open,
                limit: MAX_NESTING_DEPTH,
            });
        }
        let result = self.parse_settings_block_body(open, sentinel);
        self.depth -= 1;
        result
    }

    /// The body of [`Self::parse_settings_block_sentinel`], without the depth
    /// bookkeeping.
    fn parse_settings_block_body(
        &mut self,
        open: usize,
        sentinel: Option<(&str, &str)>,
    ) -> Result<(SettingsTree, bool), ConfigError> {
        let mut entries: Vec<SettingsEntry> = Vec::new();
        let mut saw_sentinel = false;
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                TokKind::Word(w)
                    if sentinel.is_some_and(|(k, s)| k == w && self.at_sentinel(s)) =>
                {
                    // `KEY WORD` and nothing else: consume both and push no entry, so
                    // `opt_scalar(KEY)` reads `None` downstream and the sentinel can never
                    // be mistaken for a literal value of that text.
                    self.cur.bump();
                    self.cur.bump();
                    saw_sentinel = true;
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    let kline = tok.line;
                    self.cur.bump();
                    let (value, block) = self.parse_settings_value(kline)?;
                    entries.push(SettingsEntry {
                        key,
                        line: kline,
                        value,
                        block,
                    });
                }
                // A stray `,` where an entry key was expected (ADR-0007 §2.1).
                TokKind::Comma => return Err(ConfigError::StrayComma { line: tok.line }),
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
        // Stamp the block's opening-brace line so a provider's missing-required-key
        // diagnostic (`require_present`) points at the block, not `0` (the §5 line-0
        // fix). `open` is the settings block's `{` line.
        Ok((SettingsTree::from_entries_at(entries, open), saw_sentinel))
    }

    /// Whether the token **after** the current entry key is exactly the bare word
    /// `word` followed by an entry terminator — the `KEY WORD` shape a block-level
    /// sentinel takes. A quoted `"word"`, a longer atom run (`KEY word extra`), a
    /// nested block (`KEY word { … }`), or any other value falls through to the
    /// generic value read untouched.
    fn at_sentinel(&self, word: &str) -> bool {
        matches!(self.cur.peek_at(1).map(|t| &t.kind), Some(TokKind::Word(w)) if w == word)
            && matches!(
                self.cur.peek_at(2).map(|t| &t.kind),
                None | Some(TokKind::Newline | TokKind::Semi | TokKind::RBrace)
            )
    }

    /// Read the run of consecutive value atoms (`Word`/`Str`/`Prompt`) up to a
    /// terminator (`{`, `;`, a newline, `}`, or EOF) — the shared `value := atom+`
    /// reader (ADR-0007 §2.1) behind both a settings entry's value
    /// ([`Self::parse_settings_value`]) and a top-level `const`
    /// ([`Self::parse_top_level_item`]). A `,` where an atom or terminator is
    /// expected is a [`ConfigError::StrayComma`]: lists are space-separated.
    fn read_atoms(&mut self) -> Result<Vec<String>, ConfigError> {
        let mut atoms: Vec<String> = Vec::new();
        loop {
            match self.cur.peek().map(|t| &t.kind) {
                Some(TokKind::Comma) => {
                    return Err(ConfigError::StrayComma {
                        line: self.cur.current_line(),
                    })
                }
                Some(TokKind::Word(_) | TokKind::Str(_) | TokKind::Prompt(_)) => {
                    // Guaranteed `Some` by the match above.
                    atoms.push(read_opt_value(&mut self.cur).unwrap_or_default());
                }
                // `{`, `;`, newline, `}`, or EOF terminate the value.
                _ => break,
            }
        }
        Ok(atoms)
    }

    /// Parse a `map` body (ADR-0061 §2), given the map `name` (for diagnostics) and
    /// the line of its already-consumed opening brace. Each entry is one `<key>
    /// <atom>…` row read through [`Self::read_atoms`] — the same `value := atom+`
    /// reader every RHS uses, so an entry inherits its `StrayComma` behaviour and
    /// terminates at the newline/`;`/`}`. The first atom is the key, the rest the
    /// value; the caller rejects a wholly empty map (an entry-less `map` is a fault),
    /// while the three per-entry faults are raised here:
    ///
    /// - a bare key with no value ⇒ [`ConfigError::MapEntryMissingValue`];
    /// - a key already seen in this map ⇒ [`ConfigError::DuplicateMapKey`], reported
    ///   against the second entry (with the first entry's line);
    /// - an unterminated body (EOF before `}`) ⇒ [`ConfigError::UnclosedBlock`].
    fn parse_map_body(&mut self, name: &str, open: usize) -> Result<Vec<MapEntry>, ConfigError> {
        let mut entries: Vec<MapEntry> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        loop {
            self.cur.skip_separators();
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                // A stray `,` where an entry key was expected (ADR-0007 §2.1).
                TokKind::Comma => return Err(ConfigError::StrayComma { line: tok.line }),
                TokKind::Word(_) | TokKind::Str(_) | TokKind::Prompt(_) => {
                    let entry_line = tok.line;
                    // The peek guaranteed a value atom, so `read_atoms` yields a
                    // non-empty run: the first atom is the key, the rest the value.
                    let mut atoms = self.read_atoms()?.into_iter();
                    let key = atoms.next().unwrap_or_default();
                    let value: Vec<String> = atoms.collect();
                    if value.is_empty() {
                        return Err(ConfigError::MapEntryMissingValue {
                            map: name.to_string(),
                            key,
                            line: entry_line,
                        });
                    }
                    if let Some(&first_line) = seen.get(&key) {
                        return Err(ConfigError::DuplicateMapKey {
                            map: name.to_string(),
                            key,
                            first_line,
                            second_line: entry_line,
                        });
                    }
                    seen.insert(key.clone(), entry_line);
                    entries.push(MapEntry {
                        key,
                        value,
                        line: entry_line,
                    });
                }
                // Any other lead where an entry (or `}`) was expected — a stray brace
                // most likely — is the same shape fault `env` bindings raise.
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
        Ok(entries)
    }

    /// Parse a `foreach` header — the loop variables and the map name — after the
    /// `foreach` keyword was consumed (ADR-0061 §4). Loop variables are bare `Word`s
    /// read until the **soft keyword** `in` (an operand-position word, no lexer
    /// change, exactly as `self` is a lifecycle operand, ADR-0052); the map name that
    /// follows is read through [`expect_name`] (bare or quoted, ADR-0061 §8). A header
    /// that reaches a `{`, EOF, or any non-`Word` before an `in` is a
    /// [`ConfigError::ForEachMissingIn`] shape fault located at the `foreach` line.
    ///
    /// A loop variable literally named `in` is therefore unrepresentable — acceptable,
    /// since `in` is a keyword only in this operand position. Zero variables parse
    /// (`foreach in m { }`) and are caught downstream by the loop pass as an arity
    /// mismatch.
    fn parse_foreach_header(&mut self, line: usize) -> Result<(Vec<String>, String), ConfigError> {
        let mut vars: Vec<String> = Vec::new();
        loop {
            match self.cur.peek().map(|t| &t.kind) {
                Some(TokKind::Word(w)) if w == "in" => {
                    self.cur.bump();
                    break;
                }
                Some(TokKind::Word(w)) => {
                    vars.push(w.clone());
                    self.cur.bump();
                }
                // A `{`/EOF/any other token before an `in` means the header never
                // named its map — a shape fault, not a semantic one.
                _ => return Err(ConfigError::ForEachMissingIn { line }),
            }
        }
        let map = expect_name(&mut self.cur, line)?;
        Ok((vars, map))
    }

    /// Parse a top-level `foreach` body (ADR-0061 §4/§14), given the line of its
    /// already-consumed opening brace. A **definitions-only** loop mirroring
    /// [`Self::parse_map_body`]'s brace/`UnclosedBlock` handling: only the five
    /// [`DEFINITION_KINDS`] parse (dispatched to the same production functions the top
    /// level uses), so the body captures ordinary un-stamped [`Item`]s. Any other lead
    /// — `const`, `map`, a nested `foreach`, `include`, a bare string/brace — is a
    /// [`ConfigError::ForeachBodyNotDefinition`] fault against that item's line: a
    /// purely syntactic constraint needing no merged state, and it never parses a
    /// banned nested construct (§14).
    fn parse_foreach_body(&mut self, open: usize) -> Result<Vec<Item>, ConfigError> {
        let mut body: Vec<Item> = Vec::new();
        loop {
            self.cur.skip_separators();
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                TokKind::Word(w) if DEFINITION_KINDS.contains(&w.as_str()) => {
                    self.cur.bump();
                    let item = match w.as_str() {
                        "workflow" => Item::Workflow(self.parse_workflow_def(tok.line)?),
                        "service" => Item::Service(Box::new(self.parse_service_def(tok.line)?)),
                        "agent" => Item::Agent(self.parse_agent_def(tok.line)?),
                        "sandbox" => Item::Sandbox(self.parse_sandbox_def(tok.line)?),
                        "queue" => Item::Queue(self.parse_queue_def(tok.line)?),
                        // `DEFINITION_KINDS` has exactly these five members.
                        _ => unreachable!("guarded by DEFINITION_KINDS.contains"),
                    };
                    body.push(item);
                }
                // A non-definition lead (a directive, a nested `foreach`, a stray
                // brace/comma) is not a legal body item (§14).
                _ => return Err(ConfigError::ForeachBodyNotDefinition { line: tok.line }),
            }
        }
        Ok(body)
    }

    /// Parse the value side of one settings entry, after its key was consumed:
    /// `value? block?` (ADR-0007 §2.3/§6), the two read as **independent** parts.
    ///
    /// The value is the run of consecutive atoms (`Word`/`Str`/`Prompt`) up to a
    /// terminator (`{`, `;`, a newline, `}`, or EOF): zero atoms ⇒ `None`, one ⇒
    /// [`SettingsValue::Scalar`], many ⇒ [`SettingsValue::List`]. A `{ … }` that
    /// follows becomes the entry's `block`, beside any value — there is **no fold**
    /// of the scalar into the block, so `move_to "Done" { at top }` yields
    /// `value: Some(Scalar("Done")), block: Some({ at "top" })`. A bare key with
    /// neither part is a flag (`value: None, block: None`).
    ///
    /// A `,` anywhere a value atom or terminator is expected is rejected with
    /// [`ConfigError::StrayComma`]: lists are space-separated (ADR-0007 §2.1).
    #[allow(clippy::type_complexity)]
    fn parse_settings_value(
        &mut self,
        line: usize,
    ) -> Result<(Option<SettingsValue>, Option<SettingsTree>), ConfigError> {
        let atoms = self.read_atoms()?;
        // Zero atoms ⇒ no value; one ⇒ a scalar; many ⇒ a list (ADR-0007 §2.1).
        let value = match <[String; 1]>::try_from(atoms) {
            Ok([only]) => Some(SettingsValue::Scalar(only)),
            Err(atoms) if atoms.is_empty() => None,
            Err(atoms) => Some(SettingsValue::List(atoms)),
        };
        let block = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
            Some(self.consume_block(line)?)
        } else {
            None
        };
        Ok((value, block))
    }

    /// Parse an environment binding block (`env { … }` / the lead block of
    /// `in_env`, ADR-0023), given the line of its already-consumed opening brace.
    ///
    /// A **dedicated** binding grammar, not the vendor-blind settings tree,
    /// because its name-shape and duplicate rules differ from the settings tree.
    /// One statement shape (ADR-0023 Q4): `KEY "value"` → a literal binding with
    /// the single value atom, used verbatim.
    ///
    /// Name format and intra-block duplicates are checked by [`crate::validate`],
    /// not here (a malformed name is a semantic concern, like every other key).
    fn parse_env_bindings(&mut self, open: usize) -> Result<Vec<EnvBinding>, ConfigError> {
        let mut bindings: Vec<EnvBinding> = Vec::new();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                TokKind::Word(w) => {
                    let kline = tok.line;
                    let name = w.clone();
                    self.cur.bump();
                    let value = read_value(&mut self.cur);
                    bindings.push(EnvBinding {
                        name,
                        value,
                        line: kline,
                    });
                }
                // A stray `,` where a binding key was expected (ADR-0007 §2.1).
                TokKind::Comma => return Err(ConfigError::StrayComma { line: tok.line }),
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
        Ok(bindings)
    }

    /// Consume a `{ … }` settings block whose opening brace is the next token,
    /// returning its parsed [`SettingsTree`]. `fallback` is the line attributed
    /// to an unclosed block when the brace token has no line of its own.
    fn consume_block(&mut self, fallback: usize) -> Result<SettingsTree, ConfigError> {
        let open = self.cur.bump().map_or(fallback, |t| t.line);
        self.parse_settings_block(open)
    }

    /// Parse a `{ … }` block of steps, given the line of its opening brace.
    ///
    /// Tracks nesting depth so deeply nested blocks fault cleanly with
    /// [`ConfigError::NestingTooDeep`] instead of overflowing the stack.
    ///
    /// `owner` is the enclosing construct (``workflow `w` `` / ``service `s` ``),
    /// carried unchanged through nested step bodies so an `UnknownStep` fault renders
    /// ``unknown step `x` in <owner>`` regardless of how deeply it nests.
    fn parse_steps(&mut self, open: usize, owner: &str) -> Result<Vec<Step>, ConfigError> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            self.depth -= 1;
            return Err(ConfigError::NestingTooDeep {
                line: open,
                limit: MAX_NESTING_DEPTH,
            });
        }
        let result = self.parse_steps_body(open, owner);
        self.depth -= 1;
        result
    }

    /// The body of [`Self::parse_steps`], without the depth bookkeeping.
    fn parse_steps_body(&mut self, open: usize, owner: &str) -> Result<Vec<Step>, ConfigError> {
        let mut steps = Vec::new();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(steps);
                }
                TokKind::Word(_) => {
                    let before = self.cur.pos();
                    match self.parse_step(owner) {
                        Ok(step) => steps.push(step),
                        // Non-recovering path: propagate the first fault as before.
                        Err(e) if !self.recovering => return Err(e),
                        // Recovering path: record (unless the cascade guard swallows
                        // it), then sync to the next statement inside the block and
                        // resume. A fatal fault stops the whole scan.
                        Err(e) => {
                            if self.record_recoverable(e, before) {
                                return Ok(steps);
                            }
                            // Sync to the next statement. `skip_statement` consumes the
                            // terminating `;`/newline as it goes, so the next iteration
                            // must not then fault on a "missing separator" — treat the
                            // resumed statement as a fresh block-opening one.
                            skip_statement(&mut self.cur);
                            first = true;
                            self.guard_until = Some(self.cur.pos());
                            if self.cur.pos() == before {
                                self.cur.bump();
                            }
                        }
                    }
                }
                other => {
                    return Err(ConfigError::UnknownStep {
                        word: describe(other),
                        line: tok.line,
                        owner: owner.to_string(),
                        suggestion: None,
                    })
                }
            }
        }
    }

    fn parse_step(&mut self, owner: &str) -> Result<Step, ConfigError> {
        let Some(Token {
            kind: TokKind::Word(w),
            line,
        }) = self.cur.peek().cloned()
        else {
            // Unreachable: callers only dispatch here on a leading Word.
            return Err(ConfigError::UnexpectedBrace {
                line: self.cur.current_line(),
            });
        };
        self.cur.bump();
        match w.as_str() {
            "run_agent" => {
                // The call-site name is read bare-or-quoted via `expect_value`
                // (`run_agent planner` == `run_agent "planner"`); a truly-absent
                // name still faults exactly as `expect_name` did (a `{` ⇒
                // UnexpectedBrace, EOF ⇒ UnclosedBlock).
                let name = expect_value(&mut self.cur, line)?;
                // The override block is optional (`run_agent NAME override?`,
                // ADR-0007 §6). The `{` must open on the same line as the name (a
                // newline ends a block-less call), mirroring `worker`'s optional
                // block, so a bare `run_agent NAME` never mistakes a following
                // step's block for its override.
                let over = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
                    let open = self.cur.bump().map_or(line, |t| t.line);
                    self.parse_run_agent_override(open)?
                } else {
                    AgentOverride::default()
                };
                Ok(Step::RunAgent { name, over })
            }
            "run_workflow" => Ok(Step::RunWorkflow {
                name: read_value(&mut self.cur),
            }),
            "run_cmd" | "run_plugin" | "path_exists" | "is_file" | "is_dir" | "delete_file"
            | "delete_dir" | "create_dir" => {
                // The fallible command steps (ADR-0033 §2): an operand then an
                // optional same-line prop bag. Shared with the `if`-guard form via
                // `parse_command_like`; in statement position the bag is never
                // ambiguous (a same-line `{` is always the bag).
                //
                // DECIDE D54: the operand is read by `read_value`, which accepts an
                // empty-string literal — `run_cmd ""` / `is_file ""` parse to a
                // step with an empty command/path. An empty operand is a legal (if
                // useless) value, not a parse fault; the runtime, not the grammar,
                // decides what an empty command means.
                self.parse_command_like(&w, BagPos::Statement, line)
            }
            // DECIDE N126: `break` always parses to `Step::Break`, wherever it
            // appears — a `break` outside any loop is *not* a parse fault. Loop
            // scoping is a validate/runtime concern; the one load-time rule is that
            // a `break` escaping an enclosing `in_parallel` is rejected later
            // (`validate::reject_break_escaping_parallel`), never here.
            "break" => Ok(Step::Break { line }),
            // `afkd_quit` parses to `Step::AfkdQuit` wherever it appears — a nullary
            // keyword step like `break`, with no operand and no block (ADR-0049 §3,
            // renamed by ADR-0052 §2). Any "only meaningful under a live supervisor"
            // judgement is a validate/runtime concern, not a grammar one.
            "afkd_quit" => Ok(Step::AfkdQuit { line }),
            // `afkd_reload` parses to `Step::AfkdReload` wherever it appears — a
            // nullary keyword step like `afkd_quit`, with no operand and no block
            // (reload is process-global, so there is no target). Applying the
            // reload is a runtime concern, not a grammar one.
            "afkd_reload" => Ok(Step::AfkdReload { line }),
            // `afkd_queue <lane> { parallelism <n> }` (ADR-0052 §11), in its own
            // production for the reason `parse_command_like` is in one: `parse_step`
            // recurses one frame per nested block, up to `MAX_NESTING_DEPTH`, so every
            // arm's locals are paid for at every level of a deeply nested body.
            "afkd_queue" => self.parse_afkd_queue(line),
            // The four per-service lifecycle verbs (ADR-0052 §3), one shape:
            // `keyword <self|name> { wait <bool>; timeout <dur> }?`. Parse stays
            // purely structural — `afkd_start self`, an unknown service name, and a
            // `self` that asks to `wait` are all registry-aware or semantic rules,
            // so they belong to `validate` (§8).
            "afkd_start" | "afkd_stop" | "afkd_restart" | "afkd_trigger" => {
                let action = match w.as_str() {
                    "afkd_start" => LifecycleAction::Start,
                    "afkd_stop" => LifecycleAction::Stop,
                    "afkd_restart" => LifecycleAction::Restart,
                    // The match arm above admits nothing else.
                    _ => LifecycleAction::Trigger,
                };
                let target = self.parse_lifecycle_target(action, line)?;
                // The prop bag is optional and **same-line**, the `run_agent`/`run_cmd`
                // rule verbatim (a `Newline` token intervenes otherwise), so a bare
                // `afkd_stop nightly` never swallows the next step's block.
                let props = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
                    let open = self.cur.bump().map_or(line, |t| t.line);
                    self.parse_lifecycle_props(action, open)?
                } else {
                    LifecycleProps::default()
                };
                Ok(Step::AfkdLifecycle {
                    action,
                    target,
                    wait: props.wait,
                    timeout: props.timeout,
                    line,
                })
            }
            "in_worktree" => {
                // `in_worktree <rev> { steps }` (ADR-0015 §3): an execution-context
                // wrapper. The `<rev>` is the revision the copy is cut from, read as
                // a value-only operand; the optional `from` keyword was dropped, so
                // the bare revision expression follows the keyword directly.
                let rev = read_value(&mut self.cur);
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open, owner)?;
                Ok(Step::InWorktree { rev, body })
            }
            "in_sandbox" => {
                // `in_sandbox NAME { steps }` (ADR-0015 §2): an execution-context
                // wrapper taking a **named reference only** — `NAME` is a bare word
                // pointing at a top-level `sandbox NAME { … }`; an inline policy
                // block is not allowed at the step (the body slot is steps). The
                // name is resolved against the defined sandboxes by `validate`.
                let name = expect_name(&mut self.cur, line)?;
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open, owner)?;
                Ok(Step::InSandbox { name, body })
            }
            "if" => {
                // `if <guard> { body } [else { else_body }]` (ADR-0033 §2, ADR-0039,
                // ADR-0053). The guard is a boolean expression over command steps
                // (`&&`, `||`, `not`, parens), parsed by `parse_guard`; a non-keyword
                // leaf is a load-time fault (ADR-0038). A trailing `else` adds the
                // branch run when the guard does not hold — recognized only
                // positionally here, never as a step keyword.
                let guard = self.parse_guard(line)?;
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open, owner)?;
                // A trailing `else` must follow the body's `}` directly (same line);
                // otherwise the block loop reads the next statement as usual.
                let else_body = if matches!(
                    self.cur.peek().map(|t| &t.kind),
                    Some(TokKind::Word(w)) if w == "else"
                ) {
                    self.cur.bump();
                    let else_open = expect_open_brace(&mut self.cur, line)?;
                    self.parse_steps(else_open, owner)?
                } else {
                    Vec::new()
                };
                Ok(Step::If {
                    guard,
                    body,
                    else_body,
                })
            }
            "times" => {
                // DECIDE B22/D51: the count is an optional leading scalar parsed
                // as a `u32`, read bare or quoted through `read_opt_value`. `times 0`
                // is valid and means zero iterations (the body never runs) — 0 is a
                // well-formed count, not a fault. A missing count or a non-numeric
                // value degrades to 1 (the lenient leaf-step idiom, shared with
                // `sleep`/agent `timeout`): `times "3"` counts as 3 and `times abc`
                // (or `times "abc"`) as 1, so bare and quoted spellings agree.
                let times = read_opt_value(&mut self.cur)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open, owner)?;
                Ok(Step::Repeat { times, body })
            }
            "sleep" => {
                // `sleep <duration>`: a value-only leaf (ADR-0009 §7). The value
                // after `sleep` (bare or quoted) is parsed by the existing
                // `parse_duration` (`10s`/`15m`/`1h`) — no new value syntax. A missing
                // or malformed duration falls back to a zero wait (an immediate no-op),
                // the same lenient leaf-step idiom `times`'s bad count (→ 1) and the
                // agent `timeout`'s bad value (→ default) use: a typo degrades to a
                // harmless default rather than minting a new error surface.
                let dur = read_opt_value(&mut self.cur)
                    .as_deref()
                    .and_then(parse_duration)
                    .unwrap_or(Duration::ZERO);
                Ok(Step::Sleep { dur })
            }
            "in_parallel" => {
                // `in_parallel { body }`: a value-less, option-less scoping step
                // (ADR-0009 §2/§3) — the same trailing-`{}` block grammar as
                // `worktree`/`times`/`if`, minus the value. Each direct child of
                // the body is one concurrent branch; the engine runs them
                // concurrently and fail-fast-joins (§4). No lexer change: the body
                // is the existing block, parsed by `parse_steps`.
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open, owner)?;
                Ok(Step::InParallel { body })
            }
            "in_env" => {
                // `in_env { <bindings> } { steps }` (ADR-0023): a two-block
                // execution-context wrapper — a leading binding block then the
                // trailing step body. Both blocks are mandatory, so there is no
                // ambiguity between the bindings block and the body block.
                let open = expect_open_brace(&mut self.cur, line)?;
                let bindings = self.parse_env_bindings(open)?;
                let body_open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(body_open, owner)?;
                Ok(Step::InEnv { bindings, body })
            }
            "fail" => {
                // `fail` / `fail "reason"` (ADR-0039 §2): abort the sequence with an
                // explicit fault. The optional reason is a same-line quoted string
                // **or a bare single word** (D1): a `{`/`,` operand is still rejected,
                // while a newline/`;`/`}`/EOF ends the bare form (`reason: None`).
                // `file` is stamped at splice; `line` is the `fail` keyword's line,
                // as `break`.
                let reason = match self.cur.peek().cloned() {
                    Some(Token {
                        kind: TokKind::Str(s),
                        ..
                    }) => {
                        self.cur.bump();
                        Some(s)
                    }
                    Some(Token {
                        kind: TokKind::Word(w),
                        ..
                    }) => {
                        self.cur.bump();
                        Some(w)
                    }
                    Some(Token {
                        kind: TokKind::Newline | TokKind::Semi | TokKind::RBrace,
                        ..
                    })
                    | None => None,
                    Some(t) => return Err(ConfigError::UnexpectedBrace { line: t.line }),
                };
                Ok(Step::Fail {
                    reason,
                    line,
                    file: None,
                })
            }
            // Extracted to a helper (not inlined here) so the header/body locals live
            // in their own frame, keeping `parse_step`'s frame — walked once per nesting
            // level of *any* block — from growing (the deep-nesting stack bound is
            // calibrated against it).
            "foreach" => self.parse_step_foreach(line, owner),
            _ => Err(ConfigError::UnknownStep {
                suggestion: crate::suggest::nearest(&w, STEP_KEYWORDS),
                word: w,
                line,
                owner: owner.to_string(),
            }),
        }
    }

    /// Parse a `foreach k v… in NAME { <steps> }` step (ADR-0061 §4, step position),
    /// given the `foreach` keyword's already-consumed line. Reuses the top-level
    /// header reader (`k v… in NAME`, `in` a soft keyword, NAME bare-or-quoted) and the
    /// shared `parse_steps` body. The loop pass ([`crate::loops`]) expands this to N
    /// inline steps before lowering; a nested `foreach`, the `break` rule, and an
    /// undefined/mismatched map are all its concern, not the grammar's — this stays
    /// purely structural. Kept out of [`Self::parse_step`]'s body so its locals do not
    /// enlarge that per-nesting-level frame.
    fn parse_step_foreach(&mut self, line: usize, owner: &str) -> Result<Step, ConfigError> {
        let (vars, map) = self.parse_foreach_header(line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        let body = self.parse_steps(open, owner)?;
        Ok(Step::ForEach {
            vars,
            map,
            body,
            line,
        })
    }

    /// Parse a `run_agent NAME { … }` call-site override block (ADR-0007 §4/§6),
    /// given the line of its already-consumed opening brace.
    ///
    /// The block overrides any subset of the agent's definition for this one
    /// invocation; `prompt` was never special — it is just the override always
    /// supplied (ADR-0007 §4). Recognized keys ([`AGENT_OVERRIDE_KEYS`]):
    ///
    /// - `prompt`/`prompt_file` → the call-site [`Prompt`].
    /// - `timeout <duration>` → the deadline override (replace).
    /// - `worker { … }` → the **kindless** worker-setting overrides, parsed by the
    ///   same uniform settings grammar as an agent body. A *kind word* here
    ///   (`worker other-worker { … }`) is a hard
    ///   [`ConfigError::WorkerKindAtCallSite`]: the worker kind is the agent's
    ///   type and cannot be changed at the call site (§4.2), so it is simply
    ///   absent from the override grammar.
    /// - any other key → a recorded unknown-override property (with a "did you
    ///   mean …?" hint), rejected by [`crate::validate`] exactly like an unknown
    ///   agent-body key.
    fn parse_run_agent_override(&mut self, open: usize) -> Result<AgentOverride, ConfigError> {
        let mut over = AgentOverride::default();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(over);
                }
                // DECIDE E60: `prompt` and `prompt_file` both write the single
                // `over.prompt` slot, so when both appear the **last one wins** (a
                // later key replaces an earlier one) — they are not additive and a
                // duplicate is not a fault. `prompt` was never special; it is the
                // override you always supply (ADR-0007 §4).
                TokKind::Word(w) if w == "prompt" => {
                    self.cur.bump();
                    over.prompt = Prompt::Inline(read_value(&mut self.cur));
                }
                TokKind::Word(w) if w == "prompt_file" => {
                    self.cur.bump();
                    over.prompt = Prompt::File(read_value(&mut self.cur));
                }
                TokKind::Word(w) if w == "timeout" => {
                    self.cur.bump();
                    // Lenient like the agent-level `timeout`: a malformed value
                    // leaves the override's timeout unset (the definition's wins).
                    over.timeout = read_opt_value(&mut self.cur)
                        .as_deref()
                        .and_then(parse_duration);
                }
                TokKind::Word(w) if w == "worker" => {
                    let kline = tok.line;
                    self.cur.bump();
                    let mut block = self.parse_override_worker_block(kline)?;
                    // Promote the `skills` list out of the opaque override settings
                    // into the typed override field (ADR-0017 §3): a present
                    // `skills` (even an empty one) REPLACES the definition's list,
                    // mirroring the typed `timeout` override. The remaining settings
                    // stay opaque and deep-merge as before.
                    if block.entries().iter().any(|e| e.key == "skills") {
                        over.skills = Some(block.take_list("skills"));
                    }
                    over.worker = block;
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    self.cur.bump();
                    self.skip_unknown(key, tok.line, "run_agent override", AGENT_OVERRIDE_KEYS);
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
    }

    /// Parse a `run_cmd "…" { … }` prop bag (ADR-0037/ADR-0040), given the line of
    /// its already-consumed opening brace, and return the parsed props.
    ///
    /// Modelled on [`Self::parse_run_agent_override`] but **strict** on each value:
    /// where the agent/`sleep` paths silently fall back on a malformed duration,
    /// `run_cmd`'s props are typed and command-bounding, so a missing or
    /// unparseable value is a hard [`ConfigError::InvalidStepProp`] (ADR-0037 §1 /
    /// ADR-0040 OQ1) rather than a silent default. `detached` (ADR-0040) is a
    /// boolean read (bare or quoted) through the shared
    /// [`parse_bool`](crate::settings::parse_bool), so a truly-absent operand yields
    /// `None` and the prop is rejected the same way a bad bool value is. `detached`
    /// and `timeout`
    /// are **mutually exclusive** (a detached step never waits, so a deadline could
    /// never run): setting the second of the two is a
    /// [`ConfigError::MutuallyExclusiveProps`], reported at that prop's line so
    /// order does not matter (OQ3). An undeclared key takes the same
    /// lenient-record-then-reject path (`skip_unknown`) an unknown `run_agent`
    /// override key does, surfacing as [`ConfigError::UnknownProperty`] with the
    /// did-you-mean hint at validate time.
    ///
    /// DECIDE G76 (typed-prop half): `timeout`/`detached` are **typed fields** on
    /// [`RunCmdProps`], so a repeated prop is **last-wins** — each occurrence
    /// re-assigns the field, and no duplicate is rejected. This differs from the
    /// tree-backed bool props of the filesystem verbs, which store *both* entries
    /// and read find-first ([`Self::parse_bool_props`]); the split is pinned as-is
    /// (unifying it would be a behaviour change out of this task's scope).
    fn parse_run_cmd_props(&mut self, open: usize) -> Result<RunCmdProps, ConfigError> {
        let mut props = RunCmdProps::default();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(props);
                }
                TokKind::Word(w) if w == "timeout" => {
                    self.cur.bump();
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(parse_duration) {
                        // A detached step never waits, so a deadline is dead config:
                        // reject the pair at the second prop's line (OQ3).
                        Some(_) if props.detached => {
                            return Err(ConfigError::MutuallyExclusiveProps {
                                step: "run_cmd",
                                a: "detached",
                                b: "timeout",
                                line: tok.line,
                            })
                        }
                        Some(dur) => props.timeout = Some(dur),
                        None => {
                            return Err(ConfigError::InvalidStepProp {
                                step: "run_cmd",
                                prop: "timeout".into(),
                                value: raw.unwrap_or_default(),
                                expected: "duration".into(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) if w == "detached" => {
                    self.cur.bump();
                    // Read bare or quoted via `read_opt_value`; only a truly-absent
                    // operand yields `None` and the prop is rejected as a bad boolean
                    //.
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(crate::settings::parse_bool) {
                        // Only `detached true` contradicts a `timeout` (a detached
                        // step never waits, so the deadline is dead config).
                        // `detached false` is indistinguishable from omitting the
                        // prop, so it coexists with `timeout` — mirroring the
                        // `timeout` arm's `if props.detached` truthiness gate, which
                        // keeps the rejection order-independent.
                        Some(true) if props.timeout.is_some() => {
                            return Err(ConfigError::MutuallyExclusiveProps {
                                step: "run_cmd",
                                a: "detached",
                                b: "timeout",
                                line: tok.line,
                            })
                        }
                        Some(b) => props.detached = b,
                        None => {
                            return Err(ConfigError::InvalidStepProp {
                                step: "run_cmd",
                                prop: "detached".into(),
                                value: raw.unwrap_or_default(),
                                expected: "boolean".into(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    self.cur.bump();
                    self.skip_unknown(key, tok.line, "run_cmd", RUN_CMD_KEYS);
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
    }

    /// Parse a service's `queue NAME { … }` reference bag, given the line of its
    /// already-consumed opening brace, and return the level it names.
    ///
    /// The [`Self::parse_run_cmd_props`] shape with one typed prop: a
    /// [`Self::require_separator`] loop, `RBrace` returns, EOF is an
    /// [`ConfigError::UnclosedBlock`], and an undeclared key takes the lenient
    /// record-then-reject path ([`Self::skip_unknown`]) so it surfaces as an
    /// [`ConfigError::UnknownProperty`] with a did-you-mean hint at validate time.
    ///
    /// `priority` is **strict**, like `run_cmd`'s typed props and unlike the agent
    /// paths' silent fallbacks: the level decides who takes a shared lane, so a
    /// misspelling that quietly meant `normal` would be a scheduling change nobody
    /// asked for. The value is read bare-or-quoted through [`read_opt_value`], so only a
    /// truly-absent operand yields `None` — and that is rejected as the same
    /// [`ConfigError::InvalidQueuePriority`] a bad word is, carrying an empty value.
    ///
    /// The level is **not** const-substituted: it is parsed here, like `autostart`'s
    /// boolean and `instances`' count, so `priority @LEVEL` faults on the literal. The
    /// lane *name* keeps its substitution (`crate::consts`).
    ///
    /// DECIDE G76 (typed-prop half): the level is a typed field, so a repeated
    /// `priority` is **last-wins** — each occurrence re-assigns it and no duplicate is
    /// rejected, exactly as `run_cmd`'s `timeout`/`detached` behave.
    fn parse_queue_props(&mut self, open: usize) -> Result<QueuePriority, ConfigError> {
        let mut priority = QueuePriority::default();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(priority);
                }
                TokKind::Word(w) if w == "priority" => {
                    self.cur.bump();
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(QueuePriority::from_word) {
                        Some(level) => priority = level,
                        None => {
                            return Err(ConfigError::InvalidQueuePriority {
                                value: raw.unwrap_or_default(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    self.cur.bump();
                    self.skip_unknown(key, tok.line, "queue", QUEUE_KEYS);
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
    }

    /// Read a lifecycle verb's required `self | <name>` operand (ADR-0052 §3).
    ///
    /// The accepted token kinds are [`expect_value`]'s — a bare `Word`, a quoted
    /// `Str`, or a `Prompt` — read through the same [`read_opt_value`], so
    /// `afkd_stop nightly` and `afkd_stop "nightly"` are equivalent. The *value*
    /// `self` selects [`LifecycleTarget::SelfService`] whichever way it is spelled,
    /// which is the only reading under which the bare and quoted forms agree.
    ///
    /// A missing operand does **not** replay `expect_value`'s faults: ADR-0052 §2
    /// requires a bare `afkd_restart` — the un-migrated daemon step — to fault with a
    /// hint pointing at `afkd_quit`, and neither `UnexpectedTopLevel` nor
    /// `UnexpectedBrace` carries a suggestion. So absence raises the verb-specific
    /// [`ConfigError::MissingLifecycleOperand`] instead.
    ///
    /// An empty operand (`afkd_stop ""`) is a value, not a parse fault — the
    /// `read_value` leniency `run_cmd ""` already has (DECIDE D54). `validate` then
    /// rejects it as an unknown service.
    fn parse_lifecycle_target(
        &mut self,
        action: LifecycleAction,
        line: usize,
    ) -> Result<LifecycleTarget, ConfigError> {
        if !matches!(
            self.cur.peek().map(|t| &t.kind),
            Some(TokKind::Word(_) | TokKind::Str(_) | TokKind::Prompt(_))
        ) {
            return Err(ConfigError::MissingLifecycleOperand {
                step: action.keyword(),
                line,
                // The one migration pointer ADR-0052 §2 mandates. Named directly, not
                // computed: `afkd_restart` → `afkd_quit` is far past `suggest::nearest`'s
                // distance-2 near-typo bound.
                suggestion: match action {
                    LifecycleAction::Restart => Some("afkd_quit".to_string()),
                    _ => None,
                },
            });
        }
        // The peek guaranteed a value atom, so the fallback is never taken.
        Ok(match read_opt_value(&mut self.cur).unwrap_or_default() {
            name if name == "self" => LifecycleTarget::SelfService,
            name => LifecycleTarget::Named(name),
        })
    }

    /// Parse a lifecycle verb's optional `{ wait <bool>; timeout <dur> }` prop bag
    /// (ADR-0052 §3), opened by the `{` at `open`.
    ///
    /// Both props are **strict**, like `run_cmd`'s: the value is read bare or quoted
    /// through [`read_opt_value`] and typed by the shared readers —
    /// [`parse_bool`](crate::settings::parse_bool) and [`parse_duration`] — so a
    /// missing or unparseable value is a [`ConfigError::InvalidStepProp`] rather than
    /// a silent default. Repeated props are last-wins (the typed-field idiom
    /// `RunCmdProps` set). An undeclared key takes the lenient
    /// record-then-reject path, surfacing as [`ConfigError::UnknownProperty`] with a
    /// did-you-mean hint at validate time.
    ///
    /// No pair is mutually exclusive here: `wait`/`timeout` compose (a bounded wait),
    /// and the half this release cannot dispatch is gated by `validate`, not by the
    /// grammar.
    fn parse_lifecycle_props(
        &mut self,
        action: LifecycleAction,
        open: usize,
    ) -> Result<LifecycleProps, ConfigError> {
        let step = action.keyword();
        let mut props = LifecycleProps::default();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(props);
                }
                TokKind::Word(w) if w == "wait" => {
                    self.cur.bump();
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(crate::settings::parse_bool) {
                        Some(b) => props.wait = Some(b),
                        None => {
                            return Err(ConfigError::InvalidStepProp {
                                step,
                                prop: "wait".into(),
                                value: raw.unwrap_or_default(),
                                expected: "boolean".into(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) if w == "timeout" => {
                    self.cur.bump();
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(parse_duration) {
                        Some(dur) => props.timeout = Some(dur),
                        None => {
                            return Err(ConfigError::InvalidStepProp {
                                step,
                                prop: "timeout".into(),
                                value: raw.unwrap_or_default(),
                                expected: "duration".into(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    self.cur.bump();
                    self.skip_unknown(key, tok.line, step, LIFECYCLE_KEYS);
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
    }

    /// Parse an `if` guard (ADR-0033 §2, ADR-0053 §2): the boolean expression the
    /// conditional evaluates for truthiness, read before the mandatory `{ body }`.
    ///
    /// ```text
    /// guard   := or_expr
    /// or_expr := and_expr ( "||" and_expr )*
    /// and_expr:= unary    ( "&&" unary    )*
    /// unary   := "not" unary | primary
    /// primary := "(" or_expr ")" | command
    /// ```
    ///
    /// Precedence is `not` > `&&` > `||`, and `&&`/`||` are left-associative.
    /// Parens leave no trace in the [`Guard`] tree.
    ///
    /// The bag policy is decided **once**, here, from
    /// [`Cursor::guard_is_compound`]: a compound guard's leaves never take a prop
    /// bag (ADR-0053 §5), because inside an expression a `{` only ever opens the
    /// if-body. A solo guard keeps today's one-block lookahead. The decision is
    /// threaded down as [`BagPos`].
    ///
    /// `budget` charges one node per `not`, `&&`, `||` and `(`, bounded by
    /// [`MAX_NESTING_DEPTH`], so a pathological `((((…` can neither recurse the
    /// parser off its stack nor build a tree whose `Drop` would.
    fn parse_guard(&mut self, line: usize) -> Result<Guard, ConfigError> {
        let pos = if self.cur.guard_is_compound() {
            BagPos::GuardCompound
        } else {
            BagPos::GuardSolo
        };
        let mut budget = 0usize;
        self.parse_or_expr(pos, &mut budget, line)
    }

    /// `or_expr := and_expr ( "||" and_expr )*` — left-associative.
    fn parse_or_expr(
        &mut self,
        pos: BagPos,
        budget: &mut usize,
        line: usize,
    ) -> Result<Guard, ConfigError> {
        let mut lhs = self.parse_and_expr(pos, budget, line)?;
        while matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::OrOr)) {
            let op = self.cur.bump().map_or(line, |t| t.line);
            self.charge_guard(budget, op)?;
            let rhs = self.parse_and_expr(pos, budget, line)?;
            lhs = Guard::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    /// `and_expr := unary ( "&&" unary )*` — left-associative, binding tighter
    /// than `||`.
    fn parse_and_expr(
        &mut self,
        pos: BagPos,
        budget: &mut usize,
        line: usize,
    ) -> Result<Guard, ConfigError> {
        let mut lhs = self.parse_unary(pos, budget, line)?;
        while matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::AndAnd)) {
            let op = self.cur.bump().map_or(line, |t| t.line);
            self.charge_guard(budget, op)?;
            let rhs = self.parse_unary(pos, budget, line)?;
            lhs = Guard::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    /// `unary := "not" unary | primary` — `not` binds tightest. The prefixes are
    /// counted iteratively and wrapped afterwards, so a long `not not not …` chain
    /// charges the budget before it ever becomes stack depth.
    fn parse_unary(
        &mut self,
        pos: BagPos,
        budget: &mut usize,
        line: usize,
    ) -> Result<Guard, ConfigError> {
        let mut nots = 0usize;
        while matches!(
            self.cur.peek().map(|t| &t.kind),
            Some(TokKind::Word(w)) if w == "not"
        ) {
            let not_line = self.cur.bump().map_or(line, |t| t.line);
            self.charge_guard(budget, not_line)?;
            nots += 1;
        }
        let mut guard = self.parse_primary(pos, budget, line)?;
        for _ in 0..nots {
            guard = Guard::Not(Box::new(guard));
        }
        Ok(guard)
    }

    /// `primary := "(" or_expr ")" | command` — the single place a guard leaf is
    /// demanded, so every degenerate guard shape (`if a &&`, `if ()`, `if not`)
    /// lands on the one [`ConfigError::GuardNotCommand`] surface.
    fn parse_primary(
        &mut self,
        pos: BagPos,
        budget: &mut usize,
        line: usize,
    ) -> Result<Guard, ConfigError> {
        if let Some(Token {
            kind: TokKind::LParen,
            line: open,
        }) = self.cur.peek().cloned()
        {
            self.cur.bump();
            self.charge_guard(budget, open)?;
            let inner = self.parse_or_expr(pos, budget, line)?;
            if !matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::RParen)) {
                return Err(ConfigError::UnclosedGuardParen { line: open });
            }
            self.cur.bump();
            return Ok(inner);
        }
        if let Some(Token {
            kind: TokKind::Word(w),
            ..
        }) = self.cur.peek().cloned()
        {
            if COMMAND_KEYWORDS.contains(&w.as_str()) {
                self.cur.bump();
                let cmd = self.parse_command_like(&w, pos, line)?;
                return Ok(Guard::Cmd(Box::new(cmd)));
            }
        }
        // Not a command keyword. Classify the leading-token shape so the wording
        // layer can diagnose the specific fault: a bareword that isn't a guard
        // command steers toward the nearest guard command (a "did you mean …?");
        // the removed bare-string form and a degenerate guard carry no candidate.
        let (lead, found, suggestion) = match self.cur.peek().map(|t| t.kind.clone()) {
            Some(TokKind::Word(w)) => {
                let suggestion = crate::suggest::nearest(&w, COMMAND_KEYWORDS);
                (GuardLead::Word, describe(&TokKind::Word(w)), suggestion)
            }
            Some(TokKind::Str(s)) => (GuardLead::Str, describe(&TokKind::Str(s)), None),
            Some(other) => (GuardLead::Other, describe(&other), None),
            None => (GuardLead::Other, "end of input".to_string(), None),
        };
        Err(ConfigError::GuardNotCommand {
            lead,
            found,
            line: self.cur.peek().map_or(line, |t| t.line),
            suggestion,
        })
    }

    /// Charge one node against the guard expression's budget, faulting with the
    /// existing [`ConfigError::NestingTooDeep`] backstop on overrun.
    fn charge_guard(&self, budget: &mut usize, line: usize) -> Result<(), ConfigError> {
        *budget += 1;
        if *budget > MAX_NESTING_DEPTH {
            return Err(ConfigError::NestingTooDeep {
                line,
                limit: MAX_NESTING_DEPTH,
            });
        }
        Ok(())
    }

    /// Parse one fallible command step (ADR-0033 §2) given its already-consumed
    /// `keyword`: the operand (the command line or path) then its optional prop
    /// bag. `pos` controls bag association — see [`Self::wants_bag`].
    ///
    /// `run_cmd` keeps its typed `timeout` bag ([`Self::parse_run_cmd_props`]); the
    /// filesystem verbs read a boolean prop bag ([`Self::parse_bool_props`]) against
    /// their declared key set. The predicates declare no props, so their bag is
    /// parsed-and-validated (any key rejected, an empty bag a no-op) but nothing is
    /// stored on the variant.
    fn parse_command_like(
        &mut self,
        keyword: &str,
        pos: BagPos,
        line: usize,
    ) -> Result<Step, ConfigError> {
        match keyword {
            "run_cmd" => {
                let cmd = read_value(&mut self.cur);
                let props = if self.wants_bag(pos)? {
                    let open = self.cur.bump().map_or(line, |t| t.line);
                    self.parse_run_cmd_props(open)?
                } else {
                    RunCmdProps::default()
                };
                Ok(Step::RunCmd {
                    cmd,
                    timeout: props.timeout,
                    detached: props.detached,
                })
            }
            "run_plugin" => {
                // Two bare-or-quoted operands — the plugin name then the verb —
                // then the bag. `read_value` stops at a newline, so a bare
                // `run_plugin linear` with no verb reads an empty verb rather
                // than swallowing the next line; the wiring layer refuses it
                // against the plugin's declared verbs, where every other
                // name/verb fault is already raised (ADR-0082 §4).
                let name = read_value(&mut self.cur);
                let verb = read_value(&mut self.cur);
                let props = self.command_settings_bag(pos, line)?;
                Ok(Step::RunPlugin {
                    name,
                    verb,
                    props,
                    line,
                })
            }
            "path_exists" => {
                let path = read_value(&mut self.cur);
                // No declared props: parse-and-reject the bag, store nothing.
                self.command_bag(pos, "path_exists", PREDICATE_KEYS, line)?;
                Ok(Step::PathExists { path })
            }
            "is_file" => {
                let path = read_value(&mut self.cur);
                // No declared props: parse-and-reject the bag, store nothing.
                self.command_bag(pos, "is_file", PREDICATE_KEYS, line)?;
                Ok(Step::IsFile { path })
            }
            "is_dir" => {
                let path = read_value(&mut self.cur);
                // No declared props: parse-and-reject the bag, store nothing.
                self.command_bag(pos, "is_dir", PREDICATE_KEYS, line)?;
                Ok(Step::IsDir { path })
            }
            "delete_file" => {
                let path = read_value(&mut self.cur);
                let props = self.command_bag(pos, "delete_file", DELETE_FILE_KEYS, line)?;
                Ok(Step::DeleteFile { path, props })
            }
            "delete_dir" => {
                let path = read_value(&mut self.cur);
                let props = self.command_bag(pos, "delete_dir", DELETE_DIR_KEYS, line)?;
                Ok(Step::DeleteDir { path, props })
            }
            "create_dir" => {
                let path = read_value(&mut self.cur);
                let props = self.command_bag(pos, "create_dir", CREATE_DIR_KEYS, line)?;
                Ok(Step::CreateDir { path, props })
            }
            // The caller (`parse_step`/`parse_primary`) only dispatches command keywords.
            other => unreachable!("parse_command_like on non-command keyword `{other}`"),
        }
    }

    /// Whether the next token opens this command's prop bag (ADR-0033 §2,
    /// ADR-0053 §5).
    ///
    /// The bag's `{` must be the next token (a same-line brace — `read_value` stops
    /// before a newline). In **statement** position that is unambiguously the bag.
    /// In a **solo guard** the conditional's own `{ body }` is also a same-line
    /// block, so the bag is consumed only when a *second* block follows it (the
    /// body): `if delete_dir "p" { force true } { … }` ⇒ bag + body, while
    /// `if is_file "p" { break }` ⇒ body only.
    ///
    /// Inside a **compound guard** no leaf may take a bag, so the one-block
    /// lookahead is repurposed as a detector: a block followed by another block,
    /// an `&&`/`||`, or a `)` was written as a bag and is a hard
    /// [`ConfigError::GuardBagInCompound`]. Anything else is the if-body.
    ///
    /// The rejected bag is **consumed** before the fault is returned. It changes
    /// nothing on the first-`Err` path, and it leaves the recovering scan on the
    /// operator rather than inside a half-read guard, so `skip_statement` resyncs
    /// past the whole `if` instead of reporting the trailing `&&` as a step.
    fn wants_bag(&mut self, pos: BagPos) -> Result<bool, ConfigError> {
        let Some(brace_line) = self
            .cur
            .peek()
            .filter(|t| matches!(t.kind, TokKind::LBrace))
            .map(|t| t.line)
        else {
            return Ok(false);
        };
        match pos {
            BagPos::Statement => Ok(true),
            BagPos::GuardSolo => Ok(self.cur.block_followed_by_block()),
            BagPos::GuardCompound => {
                if self.cur.block_followed_by_block() || self.cur.block_followed_by_guard_op() {
                    skip_statement(&mut self.cur);
                    Err(ConfigError::GuardBagInCompound { line: brace_line })
                } else {
                    Ok(false)
                }
            }
        }
    }

    /// Read this command's optional prop bag, returning the stored [`SettingsTree`]
    /// (empty when no bag is present). Shared by the boolean-prop verbs.
    fn command_bag(
        &mut self,
        pos: BagPos,
        step: &'static str,
        declared: &[&str],
        line: usize,
    ) -> Result<SettingsTree, ConfigError> {
        if self.wants_bag(pos)? {
            let open = self.cur.bump().map_or(line, |t| t.line);
            self.parse_bool_props(step, declared, open)
        } else {
            Ok(SettingsTree::default())
        }
    }

    /// Read a `run_plugin` bag, returning the stored [`SettingsTree`] (empty when
    /// no bag is present).
    ///
    /// The bag-association rule is [`Self::command_bag`]'s, to the letter: the same
    /// [`Self::wants_bag`] call, so ADR-0053 §5's compound-guard refusal
    /// ([`ConfigError::GuardBagInCompound`]) reaches this verb by construction and
    /// cannot drift from the others. Only the body parser differs — a plugin's bag
    /// holds arbitrary settings whose vocabulary lives in the plugin's manifest,
    /// not a compile-time list of boolean keys, so it is read by the generic
    /// [`Self::parse_settings_block`] and judged at load time against the verb's
    /// declaration (ADR-0082 §8).
    fn command_settings_bag(
        &mut self,
        pos: BagPos,
        line: usize,
    ) -> Result<SettingsTree, ConfigError> {
        if self.wants_bag(pos)? {
            let open = self.cur.bump().map_or(line, |t| t.line);
            self.parse_settings_block(open)
        } else {
            Ok(SettingsTree::default())
        }
    }

    /// Parse a command step's boolean prop bag (ADR-0033 §2/§3), given the line of
    /// its already-consumed opening brace, into a stored [`SettingsTree`].
    ///
    /// Mirrors [`Self::parse_run_cmd_props`]: an **undeclared** key takes the
    /// `skip_unknown` record-then-reject path (surfacing as
    /// [`ConfigError::UnknownProperty`] with a did-you-mean hint at validate time);
    /// a **declared** key's value is validated by [`parse_bool`], a bad value being
    /// a hard [`ConfigError::InvalidStepProp`]. Each declared entry is stored with
    /// its raw scalar so the engine re-reads it through
    /// [`SettingsTree::bool`](crate::SettingsTree::bool).
    ///
    /// DECIDE G76 (tree-prop half): a repeated declared key is **recorded, not
    /// rejected** — both entries are pushed onto the stored tree — and the engine's
    /// [`SettingsTree::bool`] read is **find-first**, so the first occurrence wins.
    /// This is the counterpart to the last-wins typed props of
    /// [`Self::parse_run_cmd_props`]; both are pinned as-is.
    fn parse_bool_props(
        &mut self,
        step: &'static str,
        declared: &[&str],
        open: usize,
    ) -> Result<SettingsTree, ConfigError> {
        let mut entries: Vec<SettingsEntry> = Vec::new();
        let mut first = true;
        loop {
            self.require_separator(&mut first)?;
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    break;
                }
                TokKind::Word(w) if declared.contains(&w.as_str()) => {
                    let key = w.clone();
                    self.cur.bump();
                    let raw = read_opt_value(&mut self.cur);
                    match raw.as_deref().and_then(crate::settings::parse_bool) {
                        Some(_) => entries.push(SettingsEntry {
                            key,
                            line: tok.line,
                            value: Some(SettingsValue::Scalar(raw.unwrap_or_default())),
                            block: None,
                        }),
                        None => {
                            return Err(ConfigError::InvalidStepProp {
                                step,
                                prop: key,
                                value: raw.unwrap_or_default(),
                                expected: "boolean".into(),
                                line: tok.line,
                            })
                        }
                    }
                }
                TokKind::Word(w) => {
                    let key = w.clone();
                    self.cur.bump();
                    self.skip_unknown(key, tok.line, step, declared);
                }
                _ => return Err(ConfigError::UnexpectedBrace { line: tok.line }),
            }
        }
        Ok(SettingsTree::from_entries(entries))
    }

    /// Parse the tail of an override `worker` entry: a **kindless** `{ … }` prop
    /// bag of worker-setting overrides (ADR-0007 §4.2). Unlike the agent
    /// definition's `worker [<kind>] { … }`, no kind word is allowed here — the
    /// override cannot change the agent's worker kind, so a bare-word kind before
    /// the brace is a hard [`ConfigError::WorkerKindAtCallSite`] carrying its line.
    fn parse_override_worker_block(&mut self, line: usize) -> Result<SettingsTree, ConfigError> {
        match self.cur.peek().cloned() {
            // `worker { … }` — the kindless prop bag (the only accepted form).
            Some(Token {
                kind: TokKind::LBrace,
                ..
            }) => self.consume_block(line),
            // `worker <kind> { … }` / `worker <kind>` — a kind word is forbidden.
            Some(Token {
                kind: TokKind::Word(_),
                line: kind_line,
            }) => Err(ConfigError::WorkerKindAtCallSite { line: kind_line }),
            // A bare `worker` override with no block contributes no settings.
            _ => Ok(SettingsTree::default()),
        }
    }
}

/// Classify an unrecognized top-level word as either an unknown definition kind
/// (`WORD NAME { … }`) or an unexpected statement.
fn unknown_top_level(cur: &Cursor, word_tok: &Token) -> ConfigError {
    let word = match &word_tok.kind {
        TokKind::Word(w) => w.clone(),
        other => describe(other),
    };
    let looks_like_def = matches!(cur.peek_at(1).map(|t| &t.kind), Some(TokKind::Word(_)))
        && matches!(cur.peek_at(2).map(|t| &t.kind), Some(TokKind::LBrace));
    if looks_like_def {
        ConfigError::UnknownDefinitionKind {
            suggestion: crate::suggest::nearest(&word, DEFINITION_KINDS),
            word,
            line: word_tok.line,
        }
    } else {
        ConfigError::UnexpectedTopLevel {
            word,
            line: word_tok.line,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Parser tests: the structure the grammar recognizes and the parse faults it
    //! produces directly (unclosed/extra braces, unknown definition kinds and
    //! steps, deeply-nested overflow). Semantic faults the grammar only *records*
    //! for the validation pass (unknown properties, duplicate blocks) are covered
    //! in [`crate::validate`].
    //!
    //! Inputs use the redesigned DSL (ADR-0002). The core names no vendor:
    //! agent/trigger bodies are generic settings trees, so these tests use generic
    //! kinds and keys. Vendor-key validation lives in the provider crates.

    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::time::Duration;

    use proptest::prelude::*;

    use crate::*;

    /// Load a single in-memory main file named `afkd.conf`.
    fn load(src: &str) -> Result<Config, ConfigError> {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
    }

    /// The same file in **collecting** mode, for the tests that need every finding
    /// rather than the first — the surface `afkd validate` drives.
    fn load_collecting(src: &str) -> LoadOutcome {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load_collecting()
    }

    /// A `run_agent NAME` step carrying only a call-site `prompt` (no retuning).
    fn run_agent(name: &str, prompt: Prompt) -> Step {
        Step::RunAgent {
            name: name.into(),
            over: AgentOverride {
                prompt,
                ..Default::default()
            },
        }
    }

    #[test]
    fn parses_a_minimal_workflow() {
        let cfg = load(r#"workflow hello { run_cmd "true" }"#).unwrap();
        assert_eq!(cfg.workflows.len(), 1);
        assert_eq!(cfg.workflows[0].name, "hello");
        assert_eq!(
            cfg.workflows[0].steps,
            vec![Step::RunCmd {
                cmd: "true".into(),
                timeout: None,
                detached: false
            }]
        );
    }

    /// The single step of a one-step workflow, for the focused `run_cmd` tests.
    fn only_step(src: &str) -> Step {
        let cfg = load(src).unwrap();
        cfg.workflows[0].steps[0].clone()
    }

    /// A single-command guard leaf.
    fn leaf(step: Step) -> Guard {
        Guard::Cmd(Box::new(step))
    }

    /// A `run_cmd` prop bag with a `timeout` parses to the typed duration on
    /// the step (`30m` ⇒ 1800 s), reusing the agent/`sleep` duration vocabulary.
    #[test]
    fn run_cmd_with_a_timeout_prop_carries_the_duration() {
        assert_eq!(
            only_step(r#"workflow w { run_cmd "foo" { timeout 30m } }"#),
            Step::RunCmd {
                cmd: "foo".into(),
                timeout: Some(Duration::from_secs(1800)),
                detached: false,
            }
        );
    }

    /// A bare `run_cmd` (no prop bag) carries no timeout — today's behaviour,
    /// unchanged.
    #[test]
    fn run_cmd_without_a_prop_bag_has_no_timeout() {
        assert_eq!(
            only_step(r#"workflow w { run_cmd "foo" }"#),
            Step::RunCmd {
                cmd: "foo".into(),
                timeout: None,
                detached: false,
            }
        );
    }

    /// Validity of the value is purely "does it parse as a duration" — a very
    /// short but well-formed `50ms` loads successfully.
    #[test]
    fn run_cmd_accepts_a_very_short_but_well_formed_timeout() {
        assert_eq!(
            only_step(r#"workflow w { run_cmd "foo" { timeout 50ms } }"#),
            Step::RunCmd {
                cmd: "foo".into(),
                timeout: Some(Duration::from_millis(50)),
                detached: false,
            }
        );
    }

    /// An undeclared `run_cmd` prop is a load error. A wholly unrelated key
    /// (`frob`) has no near match, so no did-you-mean is offered; a near typo of a
    /// declared key (`timoeut`) carries the `timeout` suggestion.
    #[test]
    fn run_cmd_undeclared_prop_is_a_load_error() {
        match load(r#"workflow w { run_cmd "x" { frob 1m } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "frob");
                assert_eq!(context, "run_cmd");
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-property for `frob`, got {other:?}"),
        }
        match load(r#"workflow w { run_cmd "x" { timoeut 1m } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "timoeut");
                assert_eq!(context, "run_cmd");
                assert_eq!(suggestion.as_deref(), Some("timeout"));
            }
            other => panic!("expected unknown-property for `timoeut`, got {other:?}"),
        }
    }

    /// A `run_cmd` `timeout` value may be bare or quoted; both parse to the same
    /// typed duration — `{ timeout 30s }` == `{ timeout "30s" }`.
    #[test]
    fn run_cmd_timeout_accepts_bare_or_quoted() {
        let bare = only_step(r#"workflow w { run_cmd "x" { timeout 30s } }"#);
        let quoted = only_step(r#"workflow w { run_cmd "x" { timeout "30s" } }"#);
        assert_eq!(bare, quoted);
        assert_eq!(
            bare,
            Step::RunCmd {
                cmd: "x".into(),
                timeout: Some(Duration::from_secs(30)),
                detached: false,
            }
        );
    }

    /// A malformed (or missing) `timeout` duration is a hard load error — the
    /// one deliberate divergence from the lenient agent/`sleep` paths (ADR-0037).
    #[test]
    fn run_cmd_malformed_or_missing_timeout_is_a_load_error() {
        for (src, value) in [
            (r#"workflow w { run_cmd "x" { timeout 30x } }"#, "30x"),
            (r#"workflow w { run_cmd "x" { timeout abc } }"#, "abc"),
            // A degenerate bag with the key but no value: the `}` is read as the
            // (absent) value, so nothing parses as a duration — still a load error.
            (r#"workflow w { run_cmd "x" { timeout } }"#, ""),
        ] {
            match load(src).unwrap_err() {
                ConfigError::InvalidStepProp {
                    step,
                    prop,
                    value: got,
                    expected,
                    ..
                } => {
                    assert_eq!(step, "run_cmd");
                    assert_eq!(prop, "timeout");
                    assert_eq!(expected, "duration");
                    assert_eq!(got, value, "for source {src:?}");
                }
                other => panic!("expected InvalidStepProp for {src:?}, got {other:?}"),
            }
        }
    }

    /// ADR-0040: `run_cmd "…" { detached true }` parses to a detached step
    /// carrying `detached: true` and no timeout — the launch-and-return bit.
    #[test]
    fn run_cmd_with_detached_true_parses_to_a_detached_step() {
        assert_eq!(
            only_step(r#"workflow w { run_cmd "vite dev" { detached true } }"#),
            Step::RunCmd {
                cmd: "vite dev".into(),
                timeout: None,
                detached: true,
            }
        );
    }

    /// ADR-0040: both a bare `run_cmd` and one with an empty bag default to
    /// `detached: false` — the awaited path, unchanged.
    #[test]
    fn run_cmd_without_detached_defaults_to_false() {
        assert_eq!(
            only_step(r#"workflow w { run_cmd "vite dev" }"#),
            Step::RunCmd {
                cmd: "vite dev".into(),
                timeout: None,
                detached: false,
            }
        );
        assert_eq!(
            only_step(r#"workflow w { run_cmd "x" { } }"#),
            Step::RunCmd {
                cmd: "x".into(),
                timeout: None,
                detached: false,
            }
        );
    }

    /// ADR-0040: a `detached` value that is not a boolean is a hard load
    /// error. A non-boolean value (`maybe`) fails `parse_bool`; a key with no
    /// value at all is likewise rejected. Both are `InvalidStepProp` naming the
    /// `boolean` expectation. (A *quoted* boolean like `detached "true"` is now
    /// accepted — see `run_cmd_detached_accepts_bare_or_quoted`.)
    #[test]
    fn run_cmd_bad_detached_value_is_a_load_error() {
        for (src, value) in [
            (r#"workflow w { run_cmd "x" { detached maybe } }"#, "maybe"),
            (r#"workflow w { run_cmd "x" { detached } }"#, ""),
        ] {
            match load(src).unwrap_err() {
                ConfigError::InvalidStepProp {
                    step,
                    prop,
                    value: got,
                    expected,
                    ..
                } => {
                    assert_eq!(step, "run_cmd");
                    assert_eq!(prop, "detached");
                    assert_eq!(expected, "boolean");
                    assert_eq!(got, value, "for source {src:?}");
                }
                other => panic!("expected InvalidStepProp for {src:?}, got {other:?}"),
            }
        }
    }

    /// A `run_cmd` `detached` value may be bare or quoted; both parse to the same
    /// bool — `{ detached true }` == `{ detached "true" }`.
    #[test]
    fn run_cmd_detached_accepts_bare_or_quoted() {
        let bare = only_step(r#"workflow w { run_cmd "x" { detached true } }"#);
        let quoted = only_step(r#"workflow w { run_cmd "x" { detached "true" } }"#);
        assert_eq!(bare, quoted);
        assert_eq!(
            bare,
            Step::RunCmd {
                cmd: "x".into(),
                timeout: None,
                detached: true,
            }
        );
    }

    /// ADR-0040: `detached` accepts the full shared `parse_bool` vocabulary —
    /// `false | no | 0 | off` ⇒ `false`, `true | yes | 1 | on` ⇒ `true`.
    #[test]
    fn run_cmd_detached_accepts_the_full_bool_vocabulary() {
        for word in ["false", "no", "0", "off"] {
            let src = format!(r#"workflow w {{ run_cmd "x" {{ detached {word} }} }}"#);
            assert_eq!(
                only_step(&src),
                Step::RunCmd {
                    cmd: "x".into(),
                    timeout: None,
                    detached: false,
                },
                "`{word}` must parse as false",
            );
        }
        for word in ["true", "yes", "1", "on"] {
            let src = format!(r#"workflow w {{ run_cmd "x" {{ detached {word} }} }}"#);
            assert_eq!(
                only_step(&src),
                Step::RunCmd {
                    cmd: "x".into(),
                    timeout: None,
                    detached: true,
                },
                "`{word}` must parse as true",
            );
        }
    }

    /// ADR-0040: `detached` and `timeout` on one `run_cmd` are mutually
    /// exclusive at load time, in **either** order — order-independence proven by
    /// testing both. A detached step never waits, so a deadline is dead config.
    #[test]
    fn run_cmd_detached_and_timeout_are_mutually_exclusive() {
        for src in [
            r#"workflow w { run_cmd "x" { detached true; timeout 300ms } }"#,
            r#"workflow w { run_cmd "x" { timeout 300ms; detached true } }"#,
        ] {
            match load(src).unwrap_err() {
                ConfigError::MutuallyExclusiveProps { step, a, b, .. } => {
                    assert_eq!(step, "run_cmd");
                    assert_eq!(a, "detached");
                    assert_eq!(b, "timeout");
                }
                other => panic!("expected MutuallyExclusiveProps for {src:?}, got {other:?}"),
            }
        }
    }

    /// The mutual exclusion is scoped to `detached
    /// **true**`. `detached false` is indistinguishable from omitting the prop, so
    /// it coexists with a `timeout` — in **either** order, proving the rejection is
    /// order-independent and does not over-reject the falsy value.
    #[test]
    fn run_cmd_detached_false_coexists_with_timeout_in_either_order() {
        for src in [
            r#"workflow w { run_cmd "x" { detached false; timeout 300ms } }"#,
            r#"workflow w { run_cmd "x" { timeout 300ms; detached false } }"#,
        ] {
            assert_eq!(
                only_step(src),
                Step::RunCmd {
                    cmd: "x".into(),
                    timeout: Some(Duration::from_millis(300)),
                    detached: false,
                },
                "`{src}` must load as an awaited, deadline-bounded command",
            );
        }
    }

    /// ADR-0040: a typo'd `detached` (`detahced`) still surfaces as an
    /// unknown property with a did-you-mean hint — a regression guard that adding
    /// the new key left unknown-key handling untouched.
    #[test]
    fn run_cmd_typo_of_detached_is_an_unknown_property_with_a_hint() {
        match load(r#"workflow w { run_cmd "x" { detahced true } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "detahced");
                assert_eq!(context, "run_cmd");
                assert_eq!(suggestion.as_deref(), Some("detached"));
            }
            other => panic!("expected unknown-property for `detahced`, got {other:?}"),
        }
    }

    /// A `{` on the line *after* the command is not the prop bag — `read_value`
    /// stops before the newline, so the brace opens the following construct (here
    /// it would be a stray brace), exactly as `run_agent`'s override does.
    #[test]
    fn run_cmd_prop_bag_must_open_on_the_same_line() {
        // The bag opens on the same line ⇒ parsed as the timeout.
        assert_eq!(
            only_step("workflow w { run_cmd \"foo\" { timeout 1s } }"),
            Step::RunCmd {
                cmd: "foo".into(),
                timeout: Some(Duration::from_secs(1)),
                detached: false,
            }
        );
        // A brace on the next line is NOT this step's bag.
        assert_eq!(
            only_step("workflow w {\n run_cmd \"foo\"\n run_cmd \"bar\"\n}"),
            Step::RunCmd {
                cmd: "foo".into(),
                timeout: None,
                detached: false,
            }
        );
    }

    // ---- ADR-0033: command-step prop bags, the new verbs, `if`-as-command ----

    /// A guard must begin with a command keyword (ADR-0038). A typed
    /// command (`is_file`) parses as such; the removed bare-string form
    /// (`if "test -f p"`) is a load-time `GuardNotCommand` fault (`lead: Str`)
    /// that still renders the `run_cmd` migration fix.
    #[test]
    fn if_guard_requires_a_command_keyword() {
        match only_step(r#"workflow w { if is_file "p" { break } }"#) {
            Step::If { guard, body, .. } => {
                assert_eq!(guard, leaf(Step::IsFile { path: "p".into() }));
                assert!(matches!(body.as_slice(), [Step::Break { .. }]));
            }
            other => panic!("expected if with an is_file guard, got {other:?}"),
        }
        let err = load(r#"workflow w { if "test -f p" { break } }"#).unwrap_err();
        match &err {
            ConfigError::GuardNotCommand {
                lead, suggestion, ..
            } => {
                assert_eq!(*lead, GuardLead::Str);
                assert_eq!(*suggestion, None);
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
        // The bare-string case keeps its migration fix — the migration *is* the fix.
        assert_eq!(err.card_message(), "`if` guard must start with a command");
        assert_eq!(err.fix_note(), r#"Use: if run_cmd "…" { }"#);
    }

    /// A `not`-negated bareword guard: `if not frobnicate "…/.git"`. `not` is
    /// consumed as negation, so the fault names the bareword `frobnicate`
    /// (`lead: Word`), not `not`. `frobnicate` is over the typo bound from every
    /// guard command and is no renamed keyword, so no did-you-mean fires; the fix
    /// lists the guard commands instead of the misleading `run_cmd` nudge.
    #[test]
    fn if_guard_bareword_names_the_bareword_not_run_cmd() {
        let err = load(r#"workflow w { if not frobnicate "/x/.git" { break } }"#).unwrap_err();
        match &err {
            ConfigError::GuardNotCommand {
                lead,
                found,
                suggestion,
                ..
            } => {
                assert_eq!(*lead, GuardLead::Word);
                assert_eq!(found, "frobnicate");
                assert_eq!(*suggestion, None);
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
        assert_eq!(err.card_message(), "`frobnicate` is not a guard command");
        assert_eq!(
            err.fix_note(),
            "Guard commands: run_cmd, run_plugin, path_exists, is_file, is_dir, delete_file, \
             delete_dir, create_dir"
        );
    }

    /// A bareword guard within a typo of a real guard command still earns a
    /// "did you mean …?" ahead of the valid-command list (`is_fil` → `is_file`,
    /// one edit; two to `is_dir`, so the pick is unambiguous) — the honest
    /// suggestion still fires within bound.
    #[test]
    fn if_guard_bareword_typo_suggests_the_nearest_guard_command() {
        let err = load(r#"workflow w { if is_fil "p" { break } }"#).unwrap_err();
        match &err {
            ConfigError::GuardNotCommand {
                lead, suggestion, ..
            } => {
                assert_eq!(*lead, GuardLead::Word);
                assert_eq!(suggestion.as_deref(), Some("is_file"));
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
        assert_eq!(
            err.fix_note(),
            "Did you mean `is_file`? Guard commands: run_cmd, run_plugin, path_exists, \
             is_file, is_dir, delete_file, delete_dir, create_dir"
        );
    }

    /// Degenerate non-keyword guards fault cleanly (no panic). A bareword
    /// (`if cargo_test`) is `lead: Word` (no close guard command, so no
    /// did-you-mean); an empty guard (`if {`), with no steerable token, is
    /// `lead: Other` and keeps the migration fix.
    #[test]
    fn if_guard_rejects_degenerate_non_keyword_guards() {
        match load(r#"workflow w { if cargo_test { break } }"#).unwrap_err() {
            ConfigError::GuardNotCommand {
                lead, suggestion, ..
            } => {
                assert_eq!(lead, GuardLead::Word);
                assert_eq!(suggestion, None);
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
        let err = load(r#"workflow w { if { break } }"#).unwrap_err();
        match &err {
            ConfigError::GuardNotCommand {
                lead, suggestion, ..
            } => {
                assert_eq!(*lead, GuardLead::Other);
                assert_eq!(*suggestion, None);
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
        assert_eq!(err.fix_note(), r#"Use: if run_cmd "…" { }"#);
    }

    /// A guard command carrying its own prop bag,
    /// `if delete_dir "p" { force true } { … }` — the first block is the bag, the
    /// second is the body. The same-line rule alone cannot tell them apart (the
    /// body is also same-line), so `block_followed_by_block` disambiguates.
    #[test]
    fn if_guard_command_with_a_prop_bag_then_a_body_disambiguates() {
        match only_step(r#"workflow w { if delete_dir "p" { force true } { break } }"#) {
            Step::If { guard, body, .. } => {
                let Guard::Cmd(step) = guard else {
                    panic!("expected a single-command guard, got {guard:?}")
                };
                match *step {
                    Step::DeleteDir { path, props } => {
                        assert_eq!(path, "p");
                        assert!(props.bool("force").unwrap());
                        assert!(matches!(body.as_slice(), [Step::Break { .. }]));
                    }
                    other => panic!("expected delete_dir guard, got {other:?}"),
                }
            }
            other => panic!("expected if, got {other:?}"),
        }
    }

    /// A guard command with **no** bag must not swallow the body as its bag —
    /// `if is_file "p" { break }` reads `{ break }` as the body, not a (empty)
    /// prop bag, leaving the guard prop-free.
    #[test]
    fn if_guard_command_without_a_bag_keeps_the_block_as_the_body() {
        match only_step(r#"workflow w { if delete_file "p" { break } }"#) {
            Step::If { guard, body, .. } => {
                let Guard::Cmd(step) = guard else {
                    panic!("expected a single-command guard, got {guard:?}")
                };
                match *step {
                    Step::DeleteFile { path, props } => {
                        assert_eq!(path, "p");
                        assert!(props.is_empty(), "the body block is not the bag");
                        assert!(matches!(body.as_slice(), [Step::Break { .. }]));
                    }
                    other => panic!("expected delete_file guard, got {other:?}"),
                }
            }
            other => panic!("expected if, got {other:?}"),
        }
    }

    // ---- ADR-0039: `if not`, `else`, `fail` ---------------------------------

    /// A1: a leading `not` wraps the command guard in `Guard::Not` (ADR-0053 §3 —
    /// `not` is a real unary operator now, not an `if`-only `negate` flag).
    #[test]
    fn if_not_parses_to_a_not_over_a_command_guard() {
        match only_step(r#"workflow w { if not is_file "p" { break } }"#) {
            Step::If {
                guard,
                body,
                else_body,
            } => {
                assert_eq!(
                    guard,
                    Guard::Not(Box::new(leaf(Step::IsFile { path: "p".into() })))
                );
                assert!(matches!(body.as_slice(), [Step::Break { .. }]));
                assert!(else_body.is_empty(), "no else ⇒ empty else_body");
            }
            other => panic!("expected a negated if, got {other:?}"),
        }
    }

    /// A2: a trailing `else` fills `else_body`; its absence leaves it empty.
    #[test]
    fn if_else_parses_both_bodies() {
        match only_step(r#"workflow w { if run_cmd "c" { run_cmd "t" } else { run_cmd "e" } }"#) {
            Step::If {
                guard,
                body,
                else_body,
            } => {
                assert!(matches!(guard, Guard::Cmd(_)));
                assert!(matches!(body.as_slice(), [Step::RunCmd { cmd, .. }] if cmd == "t"));
                assert!(matches!(else_body.as_slice(), [Step::RunCmd { cmd, .. }] if cmd == "e"));
            }
            other => panic!("expected an if/else, got {other:?}"),
        }
    }

    /// A2: an `if` with no `else` leaves `else_body` empty (today's shape).
    #[test]
    fn absent_else_leaves_else_body_empty() {
        match only_step(r#"workflow w { if run_cmd "c" { break } }"#) {
            Step::If { else_body, .. } => assert!(else_body.is_empty()),
            other => panic!("expected an if, got {other:?}"),
        }
    }

    /// A2: empty `then` and empty `else` blocks are both valid — `parse_steps`
    /// accepts an empty body.
    #[test]
    fn empty_then_and_empty_else_are_valid() {
        match only_step(r#"workflow w { if run_cmd "c" { } else { } }"#) {
            Step::If {
                body, else_body, ..
            } => {
                assert!(body.is_empty());
                assert!(else_body.is_empty());
            }
            other => panic!("expected an if/else, got {other:?}"),
        }
    }

    /// A3: `fail` carries no reason; `fail "boom"` carries it; `line` is the `fail`
    /// keyword's line (here line 3 of the source). A *bare-word* reason (`fail boom`)
    /// is equivalent to the quoted form — the reason is a bare-or-quoted scalar.
    #[test]
    fn fail_bare_and_with_reason_parse() {
        assert!(matches!(
            only_step("workflow w { fail }"),
            Step::Fail { reason: None, .. }
        ));
        match only_step("workflow w {\n\n  fail \"boom\"\n}") {
            Step::Fail { reason, line, file } => {
                assert_eq!(reason.as_deref(), Some("boom"));
                assert_eq!(line, 3, "line is the `fail` keyword's line");
                // `load` runs splice, so the file is stamped with the loaded path;
                // the include-aware stamping is asserted directly in resolve.rs.
                assert_eq!(file.as_deref(), Some(std::path::Path::new("afkd.conf")));
            }
            other => panic!("expected a fail, got {other:?}"),
        }
        // A bare-word reason reads identically to the quoted one.
        assert!(matches!(
            only_step("workflow w { fail boom }"),
            Step::Fail { reason: Some(r), .. } if r == "boom"
        ));
    }

    /// A4: a non-`Word`, non-terminator `fail` operand (a `{` or a `,`) is a load
    /// fault — only a quoted string or a bare single word is an accepted reason
    /// (D1). Asserts the fault, not a bespoke message.
    #[test]
    fn malformed_fail_operand_is_a_load_fault() {
        assert!(load(r#"workflow w { fail { } }"#).is_err());
        assert!(load(r#"workflow w { fail , }"#).is_err());
    }

    /// A5: `not` and `else` are recognized only positionally inside `if` — a bare
    /// `not` statement and a leading `else` block each fall through to an unknown
    /// step, no bespoke diagnostic.
    #[test]
    fn bare_not_and_leading_else_are_unknown_step() {
        assert!(matches!(
            load(r#"workflow w { not is_file "p" { break } }"#).unwrap_err(),
            ConfigError::UnknownStep { .. }
        ));
        assert!(matches!(
            load(r#"workflow w { else { break } }"#).unwrap_err(),
            ConfigError::UnknownStep { .. }
        ));
    }

    /// `delete_file "p" { force true }` stores the validated prop; the
    /// `delete_dir`/`create_dir` verbs parse with their declared props.
    #[test]
    fn command_prop_bags_parse_and_store() {
        match only_step(r#"workflow w { delete_file "p" { force true } }"#) {
            Step::DeleteFile { path, props } => {
                assert_eq!(path, "p");
                assert!(props.bool("force").unwrap());
            }
            other => panic!("expected delete_file, got {other:?}"),
        }
        match only_step(r#"workflow w { delete_dir "d" { recurse true; force yes } }"#) {
            Step::DeleteDir { path, props } => {
                assert_eq!(path, "d");
                assert!(props.bool("recurse").unwrap());
                assert!(props.bool("force").unwrap());
            }
            other => panic!("expected delete_dir, got {other:?}"),
        }
        match only_step(r#"workflow w { create_dir "d" { create_parents on } }"#) {
            Step::CreateDir { path, props } => {
                assert_eq!(path, "d");
                assert!(props.bool("create_parents").unwrap());
            }
            other => panic!("expected create_dir, got {other:?}"),
        }
    }

    /// An undeclared prop is a config-load error. `is_file` declares no
    /// props, so any key is undeclared; a near-typo of a declared key carries the
    /// did-you-mean hint, the context naming the command. Together with
    /// [`b33_empty_prop_bag_equals_no_bag_on_command_steps`] (the empty-bag half,
    /// over every command step) this is `is_file`'s `PREDICATE_KEYS` proof;
    /// `path_exists`/`is_dir` have their own
    /// `*_empty_bag_is_a_no_op_and_props_are_undeclared`.
    #[test]
    fn undeclared_command_prop_is_a_load_error() {
        match load(r#"workflow w { is_file "p" { force true } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "force");
                assert_eq!(context, "is_file");
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
        match load(r#"workflow w { delete_file "p" { frce true } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "frce");
                assert_eq!(context, "delete_file");
                assert_eq!(suggestion.as_deref(), Some("force"));
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    /// `path_exists` parses as a step and as an `if`/`if not` guard — the
    /// existence half of the predicate triad.
    #[test]
    fn path_exists_parses_as_step_and_guard() {
        assert_eq!(
            only_step(r#"workflow w { path_exists "p" }"#),
            Step::PathExists { path: "p".into() },
        );
        match only_step(r#"workflow w { if path_exists "p" { break } }"#) {
            Step::If { guard, .. } => {
                assert_eq!(guard, leaf(Step::PathExists { path: "p".into() }));
            }
            other => panic!("expected if with a path_exists guard, got {other:?}"),
        }
        match only_step(r#"workflow w { if not path_exists "p" { break } }"#) {
            Step::If { guard, .. } => {
                assert_eq!(
                    guard,
                    Guard::Not(Box::new(leaf(Step::PathExists { path: "p".into() })))
                );
            }
            other => panic!("expected a negated path_exists if, got {other:?}"),
        }
    }

    /// `path_exists` declares no props, so an empty bag is a no-op and any key in
    /// it is an undeclared-property load error (proving `PREDICATE_KEYS` wired).
    #[test]
    fn path_exists_empty_bag_is_a_no_op_and_props_are_undeclared() {
        assert_eq!(
            only_step(r#"workflow w { path_exists "p" {} }"#),
            Step::PathExists { path: "p".into() },
        );
        match load(r#"workflow w { path_exists "p" { force true } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "force");
                assert_eq!(context, "path_exists");
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    /// `is_file` parses as a step and as an `if`/`if not` guard — the regular-file
    /// half of the triad's type predicates.
    #[test]
    fn is_file_parses_as_step_and_guard() {
        assert_eq!(
            only_step(r#"workflow w { is_file "p" }"#),
            Step::IsFile { path: "p".into() },
        );
        match only_step(r#"workflow w { if is_file "p" { break } }"#) {
            Step::If { guard, .. } => {
                assert_eq!(guard, leaf(Step::IsFile { path: "p".into() }));
            }
            other => panic!("expected if with an is_file guard, got {other:?}"),
        }
        match only_step(r#"workflow w { if not is_file "p" { break } }"#) {
            Step::If { guard, .. } => {
                assert_eq!(
                    guard,
                    Guard::Not(Box::new(leaf(Step::IsFile { path: "p".into() })))
                );
            }
            other => panic!("expected a negated is_file if, got {other:?}"),
        }
    }

    /// `is_dir` parses as a step and as an `if`/`if not` guard, exactly
    /// like `is_file` (its directory-predicate twin).
    #[test]
    fn is_dir_parses_as_step_and_guard() {
        assert_eq!(
            only_step(r#"workflow w { is_dir "p" }"#),
            Step::IsDir { path: "p".into() },
        );
        match only_step(r#"workflow w { if is_dir "p" { break } }"#) {
            Step::If { guard, .. } => {
                assert_eq!(guard, leaf(Step::IsDir { path: "p".into() }));
            }
            other => panic!("expected if with an is_dir guard, got {other:?}"),
        }
        match only_step(r#"workflow w { if not is_dir "p" { break } }"#) {
            Step::If { guard, .. } => {
                assert_eq!(
                    guard,
                    Guard::Not(Box::new(leaf(Step::IsDir { path: "p".into() })))
                );
            }
            other => panic!("expected a negated is_dir if, got {other:?}"),
        }
    }

    /// `is_dir` declares no props, so an empty bag is a no-op and any key
    /// in it is an undeclared-property load error (proving `PREDICATE_KEYS` wired).
    #[test]
    fn is_dir_empty_bag_is_a_no_op_and_props_are_undeclared() {
        assert_eq!(
            only_step(r#"workflow w { is_dir "p" {} }"#),
            Step::IsDir { path: "p".into() },
        );
        match load(r#"workflow w { is_dir "p" { force true } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "force");
                assert_eq!(context, "is_dir");
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    /// A near-typo of `is_dir` earns its "did you mean …?" hint (`is_dirr` is
    /// one edit from `is_dir`, three from `is_file`, so the pick is unambiguous).
    #[test]
    fn is_dir_typo_suggests_is_dir() {
        match load("workflow w {\n  is_dirr foo\n}\n").unwrap_err() {
            ConfigError::UnknownStep { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("is_dir"));
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    /// A non-boolean prop value is a hard `InvalidStepProp` naming the bad
    /// value and `expected: "boolean"`; every accepted token loads.
    #[test]
    fn bad_boolean_prop_value_is_a_load_error_and_tokens_load() {
        match load(r#"workflow w { delete_dir "d" { force maybe } }"#).unwrap_err() {
            ConfigError::InvalidStepProp {
                step,
                prop,
                value,
                expected,
                ..
            } => {
                assert_eq!(step, "delete_dir");
                assert_eq!(prop, "force");
                assert_eq!(value, "maybe");
                assert_eq!(expected, "boolean");
            }
            other => panic!("expected InvalidStepProp, got {other:?}"),
        }
        // Each accepted token loads and reads to the right value.
        for (token, expected) in [
            ("yes", true),
            ("true", true),
            ("1", true),
            ("on", true),
            ("no", false),
            ("false", false),
            ("0", false),
            ("off", false),
        ] {
            let src = format!(r#"workflow w {{ delete_file "p" {{ force {token} }} }}"#);
            match only_step(&src) {
                Step::DeleteFile { props, .. } => {
                    assert_eq!(props.bool("force").unwrap(), expected, "token {token}")
                }
                other => panic!("expected delete_file, got {other:?}"),
            }
        }
    }

    /// The same-line `{` rule — a brace on the *next* line is not the prop
    /// bag, mirroring `run_cmd`. Here the following-line `{` opens a stray block.
    #[test]
    fn prop_bag_must_open_on_the_same_line() {
        // Same line ⇒ the bag.
        match only_step("workflow w { delete_file \"p\" { force true } }") {
            Step::DeleteFile { props, .. } => assert!(props.bool("force").unwrap()),
            other => panic!("expected delete_file, got {other:?}"),
        }
        // Next line ⇒ not the bag: the brace is left for the following construct, so
        // the second step is a bare delete_file with no props.
        let cfg = load("workflow w {\n delete_file \"p\"\n delete_file \"q\"\n}").unwrap();
        assert_eq!(
            cfg.workflows[0].steps,
            vec![
                Step::DeleteFile {
                    path: "p".into(),
                    props: SettingsTree::default(),
                },
                Step::DeleteFile {
                    path: "q".into(),
                    props: SettingsTree::default(),
                },
            ],
        );
    }

    #[test]
    fn parses_all_step_kinds() {
        let cfg = load(
            r#"
            workflow w {
              run_agent planner { prompt """do it""" }
              run_workflow other
              run_cmd "echo hi"
              is_file plan.md
              delete_file scratch.txt
              in_worktree origin/main {
                if run_cmd "test -f x" { break }
                times 3 { run_cmd "loop" }
              }
            }
            agent planner { worker k { } }
            workflow other { run_cmd "true" }
            "#,
        )
        .unwrap();
        let steps = &cfg.workflows[0].steps;
        assert_eq!(steps.len(), 6);
        assert_eq!(
            steps[0],
            run_agent("planner", Prompt::Inline("do it".into()))
        );
        assert_eq!(
            steps[1],
            Step::RunWorkflow {
                name: "other".into()
            }
        );
        assert_eq!(
            steps[2],
            Step::RunCmd {
                cmd: "echo hi".into(),
                timeout: None,
                detached: false
            }
        );
        assert_eq!(
            steps[3],
            Step::IsFile {
                path: "plan.md".into()
            }
        );
        assert_eq!(
            steps[4],
            Step::DeleteFile {
                path: "scratch.txt".into(),
                props: SettingsTree::default(),
            }
        );
        match &steps[5] {
            Step::InWorktree { rev, body } => {
                assert_eq!(rev, "origin/main");
                assert!(matches!(body[0], Step::If { .. }));
                assert!(matches!(body[1], Step::Repeat { times: 3, .. }));
            }
            other => panic!("expected in_worktree, got {other:?}"),
        }
    }

    #[test]
    fn in_worktree_no_longer_accepts_the_from_keyword() {
        // ADR-0015 §3 dropped the optional `from`: `in_worktree from origin/main`
        // now reads `from` as the revision operand, so `origin/main` is left where
        // a `{` is expected — a parse fault, proving `from` is no longer special.
        let err = load("workflow w {\n  in_worktree from origin/main { }\n}\n").unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::UnexpectedBrace { .. } | ConfigError::UnknownStep { .. }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn worktree_keyword_now_faults_as_an_unknown_step() {
        // ADR-0015 §3 renamed `worktree` to `in_worktree`: the old keyword is no
        // longer a step, so it faults as unknown with **no** "did you mean …?"
        // hint — the rename adds the `in_` prefix (three edits), past the
        // near-typo bound. This is not a special case: per ADR-0069 the parser
        // remembers no former keyword, so *every* removed spelling faults this
        // way. This test is the regression lock for that rule.
        let err = load("workflow w {\n  worktree origin/main { }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep {
                word, suggestion, ..
            } => {
                assert_eq!(word, "worktree");
                assert!(suggestion.is_none(), "no migration hint: {suggestion:?}");
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    #[test]
    fn in_sandbox_parses_a_named_reference_and_a_step_body() {
        // `in_sandbox NAME { steps }` (ADR-0015 §2): an execution-context wrapper
        // taking a named reference and a uniform step body.
        let cfg = load(
            r#"
            sandbox repo-only { network none }
            workflow w {
              in_sandbox repo-only {
                run_cmd "build.sh"
                run_cmd "test.sh"
              }
            }
            "#,
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::InSandbox { name, body } => {
                assert_eq!(name, "repo-only");
                assert_eq!(body.len(), 2);
                assert_eq!(
                    body[0],
                    Step::RunCmd {
                        cmd: "build.sh".into(),
                        timeout: None,
                        detached: false
                    }
                );
            }
            other => panic!("expected in_sandbox, got {other:?}"),
        }
    }

    #[test]
    fn in_sandbox_rejects_an_inline_policy_block() {
        // An inline policy is not allowed at the step (ADR-0015 §2): the name slot
        // expects a bare word, so an opening `{` where the NAME should be faults.
        let err = load("workflow w {\n  in_sandbox { network none }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn in_sandbox_typo_suggests_the_keyword() {
        let err = load("workflow w {\n  in_sandbx repo-only { }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("in_sandbox"));
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    #[test]
    fn sleep_parses_its_duration_value() {
        // `sleep 10s` is a value-only leaf reusing the duration vocabulary
        // (ADR-0009 §7): no block, no new syntax.
        let cfg = load(r#"workflow w { sleep 10s }"#).unwrap();
        assert_eq!(
            cfg.workflows[0].steps,
            vec![Step::Sleep {
                dur: Duration::from_secs(10)
            }]
        );
    }

    #[test]
    fn sleep_with_a_bad_duration_falls_back_to_zero() {
        // A malformed/missing duration degrades to a zero (no-op) wait, the same
        // lenient leaf-step idiom `times`'s bad count and the agent `timeout`'s
        // bad value use — no new error surface (ADR-0009 §7).
        let cfg = load(r#"workflow w { sleep forever }"#).unwrap();
        assert_eq!(
            cfg.workflows[0].steps,
            vec![Step::Sleep {
                dur: Duration::ZERO
            }]
        );
    }

    /// The `sleep` duration may be bare or quoted; both parse to the same
    /// `Duration` — `sleep 10s` == `sleep "10s"`.
    #[test]
    fn sleep_accepts_bare_or_quoted_duration() {
        let bare = steps(r#"sleep 10s"#);
        let quoted = steps(r#"sleep "10s""#);
        assert_eq!(bare, quoted);
        assert_eq!(
            bare,
            vec![Step::Sleep {
                dur: Duration::from_secs(10)
            }]
        );
    }

    #[test]
    fn sleep_typo_suggests_the_keyword() {
        // `sleep` is in the step keyword set, so a near-miss earns a did-you-mean.
        let err = load("workflow w {\n  slep 10s\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("sleep"));
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    #[test]
    fn in_parallel_parses_its_direct_children_as_branches() {
        // `in_parallel { run_cmd … run_cmd … }` is a value-less, option-less
        // scoping step (ADR-0009 §2): the body parses by the same trailing-`{}`
        // grammar as `worktree`/`times`/`if`, one child per concurrent branch.
        let cfg = load(
            r#"
            workflow w {
              in_parallel {
                run_cmd "build-frontend.sh"
                run_cmd "build-backend.sh"
                run_workflow lint_pass
              }
            }
            workflow lint_pass { run_cmd "lint.sh" }
            "#,
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::InParallel { body } => {
                assert_eq!(body.len(), 3);
                assert_eq!(
                    body[0],
                    Step::RunCmd {
                        cmd: "build-frontend.sh".into(),
                        timeout: None,
                        detached: false
                    }
                );
                assert_eq!(
                    body[2],
                    Step::RunWorkflow {
                        name: "lint_pass".into()
                    }
                );
            }
            other => panic!("expected in_parallel, got {other:?}"),
        }
    }

    #[test]
    fn in_parallel_typo_suggests_the_keyword() {
        // `in_parallel` is in the step keyword set, so a near-miss earns a hint.
        let err = load("workflow w {\n  in_parralel { }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("in_parallel"));
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    // --- env / in_env (ADR-0023) -----------------------------------------------

    #[test]
    fn service_env_block_parses_literals() {
        // A service `env { … }` baseline yields the ordered literal bindings.
        let cfg = load(
            r#"
            service s {
              trigger interval { }
              env { FOO "bar"; BAZ "qux" }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        let env = &cfg.services[0].env;
        assert_eq!(env.len(), 2);
        assert_eq!(env[0].name, "FOO");
        assert_eq!(env[0].value, "bar");
        assert_eq!(env[1].name, "BAZ");
        assert_eq!(env[1].value, "qux");
    }

    #[test]
    fn in_env_parses_bindings_then_body() {
        // `in_env { <bindings> } { <body> }` parses into a `Step::InEnv` with the
        // bindings and a step body; it nests inside other wrappers.
        let cfg = load(
            r#"
            workflow w {
              times 2 {
                in_env { FOO "bar" } {
                  run_cmd "x"
                }
              }
            }
            "#,
        )
        .unwrap();
        let Step::Repeat { body, .. } = &cfg.workflows[0].steps[0] else {
            panic!("expected times");
        };
        match &body[0] {
            Step::InEnv { bindings, body } => {
                assert_eq!(bindings.len(), 1);
                assert_eq!(bindings[0].name, "FOO");
                assert_eq!(bindings[0].value, "bar");
                assert_eq!(
                    body,
                    &vec![Step::RunCmd {
                        cmd: "x".into(),
                        timeout: None,
                        detached: false
                    }]
                );
            }
            other => panic!("expected in_env, got {other:?}"),
        }
    }

    #[test]
    fn in_env_typo_suggests_the_keyword() {
        let err = load("workflow w {\n  in_emv { } { }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("in_env"));
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    #[test]
    fn env_is_a_recognized_service_key_and_absent_means_empty() {
        // A service declaring no `env` block carries an empty baseline — exactly
        // today's service.
        let cfg = load(r#"service s { trigger interval { } run { run_cmd "true" } }"#).unwrap();
        assert!(cfg.services[0].env.is_empty());
    }

    #[test]
    fn pass_is_an_ordinary_literal_binding() {
        // `pass` is no longer reserved (ADR-0023 amended): `pass FOO` parses as an
        // ordinary literal binding `name = "pass"`, `value = "FOO"`, and the
        // value-less `pass` yields an empty value — no error, no host read.
        let cfg = load(
            r#"
            service s {
              trigger interval { }
              env { pass FOO }
            }
            "#,
        )
        .unwrap();
        let env = &cfg.services[0].env;
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].name, "pass");
        assert_eq!(env[0].value, "FOO");

        let cfg = load(
            r#"
            service s {
              trigger interval { }
              env { pass }
            }
            "#,
        )
        .unwrap();
        let env = &cfg.services[0].env;
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].name, "pass");
        assert_eq!(env[0].value, "");
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let cfg = load("# a comment\nworkflow w { # trailing\n  run_cmd \"true\" # another\n}\n")
            .unwrap();
        assert_eq!(cfg.workflows[0].steps.len(), 1);
    }

    #[test]
    fn triple_quoted_prompt_is_dedented() {
        let cfg = load(
            "agent a { worker k { } }\nworkflow w {\n  run_agent a {\n    prompt \"\"\"\n      line one\n        indented\n      line three\n    \"\"\"\n  }\n}\n",
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent {
                over:
                    AgentOverride {
                        prompt: Prompt::Inline(text),
                        ..
                    },
                ..
            } => {
                assert_eq!(text, "line one\n  indented\nline three");
            }
            other => panic!("expected inline prompt, got {other:?}"),
        }
    }

    #[test]
    fn prompt_file_is_recognized() {
        let cfg = load(
            r#"agent a { worker k { } } workflow w { run_agent a { prompt_file "task.md" } }"#,
        )
        .unwrap();
        assert_eq!(
            cfg.workflows[0].steps[0],
            run_agent("a", Prompt::File("task.md".into()))
        );
    }

    #[test]
    fn run_agent_without_prompt_defaults_to_empty() {
        let cfg = load(r#"agent a { worker k { } } workflow w { run_agent a { } }"#).unwrap();
        assert_eq!(cfg.workflows[0].steps[0], run_agent("a", Prompt::Empty));
    }

    #[test]
    fn run_agent_without_an_override_block_is_a_bare_call() {
        // `run_agent NAME override?`: the override is optional (ADR-0007 §6); a
        // bare call followed by another step carries the default empty override.
        let cfg =
            load("agent a { worker k { } }\nworkflow w {\n  run_agent a\n  run_cmd \"true\"\n}\n")
                .unwrap();
        assert_eq!(cfg.workflows[0].steps[0], run_agent("a", Prompt::Empty));
        assert_eq!(
            cfg.workflows[0].steps[1],
            Step::RunCmd {
                cmd: "true".into(),
                timeout: None,
                detached: false
            }
        );
    }

    // --- call-site overrides (ADR-0007 §4/§6) ----------------------------------

    #[test]
    fn run_agent_override_carries_prompt_timeout_and_worker_settings() {
        let cfg = load(
            r#"agent coder { worker k { } } workflow w { run_agent coder { prompt """ship it"""; timeout 5m; worker { model opus; effort high } } }"#,
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent { name, over } => {
                assert_eq!(name, "coder");
                assert_eq!(over.prompt, Prompt::Inline("ship it".into()));
                assert_eq!(over.timeout, Some(Duration::from_secs(300)));
                assert_eq!(over.worker.scalar("model").unwrap(), "opus");
                assert_eq!(over.worker.scalar("effort").unwrap(), "high");
                assert!(over.retunes());
            }
            other => panic!("expected run_agent override, got {other:?}"),
        }
    }

    #[test]
    fn run_agent_prompt_only_override_does_not_retune() {
        // A prompt-only call is not a retuning override: it reuses the agent's
        // base variant (ADR-0007 §5.1).
        let cfg = load(
            r#"agent coder { worker k { } } workflow w { run_agent coder { prompt """go""" } }"#,
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent { over, .. } => assert!(!over.retunes()),
            other => panic!("expected run_agent, got {other:?}"),
        }
    }

    #[test]
    fn run_agent_override_kind_in_worker_is_a_load_time_error_with_its_line() {
        // Writing a kind word in an override `worker` is a hard config error: the
        // worker kind is the agent's type and cannot change at the call site
        // (ADR-0007 §4.2). The fault carries the offending line.
        let err = load(
            "workflow w {\n  run_agent coder {\n    worker other-worker { model opus }\n  }\n}\n",
        )
        .unwrap_err();
        match err {
            ConfigError::WorkerKindAtCallSite { line } => assert_eq!(line, 3),
            other => panic!("expected WorkerKindAtCallSite, got {other:?}"),
        }
    }

    #[test]
    fn run_agent_unknown_override_key_is_a_load_time_error_with_a_hint() {
        // An unrecognized override top-level key is rejected at load time with a
        // "did you mean …?" hint, exactly like an unknown agent-body key
        // (ADR-0007 §4.1).
        let err = load("workflow w {\n  run_agent coder {\n    timout 5m\n  }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownProperty {
                key,
                line,
                context,
                suggestion,
            } => {
                assert_eq!(key, "timout");
                assert_eq!(line, 3);
                assert_eq!(context, "run_agent override");
                assert_eq!(suggestion.as_deref(), Some("timeout"));
            }
            other => panic!("expected UnknownProperty, got {other:?}"),
        }
    }

    // --- the generic trigger shell ---------------------------------------------

    #[test]
    fn service_defaults_root_to_current_dir_and_carries_a_trigger() {
        let cfg = load(r#"service s { trigger interval { } run { run_cmd "true" } }"#).unwrap();
        let svc = &cfg.services[0];
        assert_eq!(svc.root, std::path::PathBuf::from("."));
        assert_eq!(svc.trigger.kind, "interval");
        // The core defaults nothing inside the body; an empty block is empty settings.
        assert!(svc.trigger.settings.is_empty());
        assert_eq!(svc.on_trigger.len(), 1);
        // A service with neither lifecycle hook is exactly today's service.
        assert!(svc.init.is_empty());
        assert!(svc.cleanup.is_empty());
    }

    #[test]
    fn quoted_definition_names_round_trip_through_load() {
        // ADR-0061 §8 (the widening a `service "@{repo}"` loop body needs): a
        // definition may be named with a quoted string, letting a name carry
        // spaces and punctuation that a bare word cannot express.
        let cfg = load(r#"service "media ingest" { trigger interval { } run { run_cmd "true" } }"#)
            .unwrap();
        assert_eq!(cfg.services[0].name, "media ingest");

        // A second definition kind, and a bare-vs-quoted equivalence for a plain
        // name: `workflow "hello"` reads identically to `workflow hello`.
        let cfg = load(r#"workflow "wf name" { run_cmd "true" }"#).unwrap();
        assert_eq!(cfg.workflows[0].name, "wf name");
        assert_eq!(
            load(r#"workflow "hello" { run_cmd "true" }"#)
                .unwrap()
                .workflows[0]
                .name,
            load(r#"workflow hello { run_cmd "true" }"#)
                .unwrap()
                .workflows[0]
                .name,
        );
    }

    #[test]
    fn quoted_name_keeps_an_interpolation_marker_verbatim() {
        // Slice 1 does no substitution: an `@{…}` marker inside a quoted name is
        // stored literally, ready for the later ADR-0061 loop pass.
        let cfg = load(r#"service "@{repo}_pr" { trigger interval { } run { run_cmd "true" } }"#)
            .unwrap();
        assert_eq!(cfg.services[0].name, "@{repo}_pr");
    }

    #[test]
    fn service_on_trigger_init_and_cleanup_parse_into_their_fields() {
        // ADR-0012 §2: `init`/`on_trigger`/`cleanup` each read a `{ body }` via the
        // exact step-body grammar. Here all three are present and parse into the
        // matching `Service` fields, in their declared order.
        let cfg = load(
            r#"
            workflow ship { run_cmd "ship.sh" }
            service s {
              init { run_cmd "mkdir -p .cache" }
              trigger interval { every 1h }
              run { run_workflow ship }
              cleanup { delete_file ".cache/.lock" }
            }
            "#,
        )
        .unwrap();
        let svc = &cfg.services[0];
        assert_eq!(
            svc.init,
            vec![Step::RunCmd {
                cmd: "mkdir -p .cache".into(),
                timeout: None,
                detached: false
            }]
        );
        assert_eq!(
            svc.on_trigger,
            vec![Step::RunWorkflow {
                name: "ship".into()
            }]
        );
        assert_eq!(
            svc.cleanup,
            vec![Step::DeleteFile {
                path: ".cache/.lock".into(),
                props: SettingsTree::default(),
            }]
        );
    }

    #[test]
    fn service_init_and_cleanup_default_empty_when_absent() {
        // A service declaring only `on_trigger` leaves `init`/`cleanup` empty — the
        // shape of every pre-ADR-0012 service (ADR-0012 §2).
        let cfg = load(r#"service s { trigger interval { } run { run_cmd "true" } }"#).unwrap();
        let svc = &cfg.services[0];
        assert!(svc.init.is_empty());
        assert!(svc.cleanup.is_empty());
        assert_eq!(svc.on_trigger.len(), 1);
    }

    // ---- ADR-0053: boolean expression guards --------------------------------

    /// The guard of a one-step workflow's `if`.
    fn only_guard(body: &str) -> Guard {
        match only_step(&format!("workflow w {{ {body} }}")) {
            Step::If { guard, .. } => guard,
            other => panic!("expected an if, got {other:?}"),
        }
    }

    /// A `path_exists <p>` guard leaf.
    fn pe(path: &str) -> Guard {
        leaf(Step::PathExists { path: path.into() })
    }

    /// An `is_file <p>` guard leaf.
    fn isf(path: &str) -> Guard {
        leaf(Step::IsFile { path: path.into() })
    }

    /// An `is_dir <p>` guard leaf.
    fn isd(path: &str) -> Guard {
        leaf(Step::IsDir { path: path.into() })
    }

    fn and(lhs: Guard, rhs: Guard) -> Guard {
        Guard::And(Box::new(lhs), Box::new(rhs))
    }

    fn or(lhs: Guard, rhs: Guard) -> Guard {
        Guard::Or(Box::new(lhs), Box::new(rhs))
    }

    fn not(inner: Guard) -> Guard {
        Guard::Not(Box::new(inner))
    }

    /// Precedence is `not` > `&&` > `||`: `a && b || c` groups as `(a && b) || c`,
    /// and `a || b && c` as `a || (b && c)`.
    #[test]
    fn guard_operator_precedence_is_not_over_and_over_or() {
        assert_eq!(
            only_guard(r#"if is_file "a" && is_file "b" || is_file "c" { break }"#),
            or(and(isf("a"), isf("b")), isf("c")),
        );
        assert_eq!(
            only_guard(r#"if is_file "a" || is_file "b" && is_file "c" { break }"#),
            or(isf("a"), and(isf("b"), isf("c"))),
        );
        assert_eq!(
            only_guard(r#"if is_dir "x" && not is_file "y" { break }"#),
            and(isd("x"), not(isf("y"))),
        );
        // The triad composes over the algebra: "exists, but is not a directory".
        assert_eq!(
            only_guard(r#"if path_exists "p" && not is_dir "p" { break }"#),
            and(pe("p"), not(isd("p"))),
        );
    }

    /// `&&` and `||` are left-associative: `a && b && c` is `((a && b) && c)`.
    #[test]
    fn guard_operators_are_left_associative() {
        assert_eq!(
            only_guard(r#"if is_file "a" && is_file "b" && is_file "c" { break }"#),
            and(and(isf("a"), isf("b")), isf("c")),
        );
        assert_eq!(
            only_guard(r#"if is_file "a" || is_file "b" || is_file "c" { break }"#),
            or(or(isf("a"), isf("b")), isf("c")),
        );
    }

    /// Parens override precedence and leave no trace in the tree; `not` nests.
    #[test]
    fn guard_parens_override_precedence_and_not_nests() {
        assert_eq!(
            only_guard(r#"if (is_file "a" || is_file "b") && is_file "c" { break }"#),
            and(or(isf("a"), isf("b")), isf("c")),
        );
        assert_eq!(
            only_guard(r#"if not (is_file "a" && is_file "b") { break }"#),
            not(and(isf("a"), isf("b"))),
        );
        assert_eq!(
            only_guard(r#"if not not is_file "a" { break }"#),
            not(not(isf("a"))),
        );
        // A redundant paren around a leaf is a no-op.
        assert_eq!(only_guard(r#"if (is_file "a") { break }"#), isf("a"),);
    }

    /// The operators need no surrounding whitespace: `x&&y` and `not(x)` parse to
    /// the same trees as their spaced forms (ADR-0053 §4).
    #[test]
    fn guard_operators_parse_unspaced() {
        assert_eq!(
            only_guard(r#"if is_dir "x"&&is_file "y" { break }"#),
            only_guard(r#"if is_dir "x" && is_file "y" { break }"#),
        );
        assert_eq!(
            only_guard(r#"if not(is_file "a"||is_file "b") { break }"#),
            not(or(isf("a"), isf("b"))),
        );
    }

    /// A lone `&` is not an operator (ADR-0053 §4): it lexes as a bare `Word`, so
    /// the solo guard parses and the `if` then finds a `&` where the body's `{` must
    /// be. In guard *lead* position the same `&` is a `GuardNotCommand` bareword.
    #[test]
    fn a_lone_ampersand_in_a_guard_is_a_load_error() {
        let err = load(r#"workflow w { if is_file "p" & y { break } }"#).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { .. }),
            "got {err:?}"
        );
        let err = load(r#"workflow w { if & { break } }"#).unwrap_err();
        match &err {
            ConfigError::GuardNotCommand { lead, found, .. } => {
                assert_eq!(*lead, GuardLead::Word);
                assert_eq!(found, "&");
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
    }

    /// The ambiguity killer (ADR-0053 §5): inside `&&`/`||`/`not`/parens a `{` only
    /// ever opens the if-body, so a leaf that was written with a prop bag is a hard
    /// `GuardBagInCompound` — one row per shape the detector must catch.
    #[test]
    fn a_prop_bag_on_a_leaf_inside_a_compound_guard_is_rejected() {
        for src in [
            // bag followed by `&&`
            r#"workflow w { if delete_dir "p" { force true } && is_file "q" { break } }"#,
            // bag followed by the body's `{`
            r#"workflow w { if is_file "q" && delete_dir "p" { force true } { break } }"#,
            // bag under a solo `not`, followed by the body's `{`
            r#"workflow w { if not run_cmd "c" { timeout 5s } { break } }"#,
            // bag followed by `)`
            r#"workflow w { if (delete_dir "p" { force true }) { break } }"#,
            // …and the same four shapes for `run_plugin`, which reaches `wants_bag`
            // through `command_settings_bag`: it mints no exception to ADR-0053 §5.
            r#"workflow w { if run_plugin linear has_label { name "blocked" } && is_file "q" { break } }"#,
            r#"workflow w { if is_file "q" && run_plugin linear has_label { name "blocked" } { break } }"#,
            r#"workflow w { if not run_plugin linear has_label { name "blocked" } { break } }"#,
            r#"workflow w { if (run_plugin linear has_label { name "blocked" }) { break } }"#,
        ] {
            let err = load(src).unwrap_err();
            assert!(
                matches!(err, ConfigError::GuardBagInCompound { .. }),
                "expected GuardBagInCompound for {src:?}, got {err:?}"
            );
            assert_eq!(
                err.card_message(),
                "No prop bag on a guard inside `&&`/`||`/`not`/parens"
            );
            assert_eq!(
                err.fix_note(),
                "Give the command its bag as a single-command guard, or move it into the body"
            );
        }
    }

    /// Regression lock: the **solo** guard keeps its bag, and a bagless solo guard
    /// still reads its one block as the body. Neither shape is compound, so
    /// ADR-0053 leaves both byte-identical.
    #[test]
    fn a_solo_guard_still_takes_its_prop_bag() {
        assert_eq!(
            only_guard(r#"if delete_dir "p" { force true } { break }"#),
            leaf(Step::DeleteDir {
                path: "p".into(),
                props: {
                    let cfg = load(r#"workflow w { delete_dir "p" { force true } }"#).unwrap();
                    match &cfg.workflows[0].steps[0] {
                        Step::DeleteDir { props, .. } => props.clone(),
                        other => panic!("expected delete_dir, got {other:?}"),
                    }
                },
            }),
        );
        assert_eq!(only_guard(r#"if is_file "p" { break }"#), isf("p"));
    }

    /// The rejected bag is consumed with the fault, so the recovering scan resyncs
    /// past the whole `if` and reports the bag fault **once** — never a trailing
    /// `unknown step &&` cascade on the findings card.
    #[test]
    fn a_rejected_compound_guard_bag_does_not_cascade_under_recovery() {
        for src in [
            r#"workflow w { if delete_dir "p" { force true } && is_file "q" { break } }"#,
            r#"workflow w { if is_file "q" && delete_dir "p" { force true } { break } }"#,
            r#"workflow w { if not run_cmd "c" { timeout 5s } { break } }"#,
            r#"workflow w { if (delete_dir "p" { force true }) { break } }"#,
            r#"workflow w { if run_plugin linear has_label { name "blocked" } && is_file "q" { break } }"#,
            r#"workflow w { if is_file "q" && run_plugin linear has_label { name "blocked" } { break } }"#,
            r#"workflow w { if not run_plugin linear has_label { name "blocked" } { break } }"#,
            r#"workflow w { if (run_plugin linear has_label { name "blocked" }) { break } }"#,
        ] {
            let toks = crate::lexer::lex(src);
            let (_parsed, errors, stopped) = super::parse_recovering(&toks);
            assert!(!stopped, "a recoverable fault does not stop the scan");
            assert_eq!(errors.len(), 1, "{src:?} collected {errors:?}");
            assert!(
                matches!(errors[0], ConfigError::GuardBagInCompound { .. }),
                "{src:?} got {:?}",
                errors[0]
            );
        }
    }

    /// The **bodyless** compound shape is the one place the precise error does not
    /// run (ADR-0053 §5, documented gap): with no second block, `{ force true }` is
    /// read as the if-body, so the author gets `UnknownStep: force`. Pinned so the
    /// gap cannot change silently.
    #[test]
    fn a_bodyless_compound_guard_bag_reports_unknown_step_not_the_bag_fault() {
        let err =
            load(r#"workflow w { if is_file "q" && delete_dir "p" { force true } }"#).unwrap_err();
        match &err {
            ConfigError::UnknownStep { word, .. } => assert_eq!(word, "force"),
            other => panic!("expected UnknownStep, got {other:?}"),
        }
    }

    /// An unclosed `(` in a guard is its own shape fault, pointing at the `(`.
    #[test]
    fn an_unclosed_guard_paren_is_rejected() {
        let err = load(r#"workflow w { if (is_file "a" && is_file "b" { break } }"#).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedGuardParen { .. }),
            "got {err:?}"
        );
        assert_eq!(err.card_message(), "Unclosed `(` in `if` guard");
        assert_eq!(err.fix_note(), "Add the matching `)`");
    }

    /// Every degenerate expression shape still lands on the one `GuardNotCommand`
    /// surface — `parse_primary` is the single place a leaf is demanded.
    #[test]
    fn degenerate_compound_guards_still_fault_as_guard_not_command() {
        for src in [
            r#"workflow w { if is_file "a" && { break } }"#,
            r#"workflow w { if is_file "a" || }"#,
            r#"workflow w { if ( ) { break } }"#,
            r#"workflow w { if not { break } }"#,
        ] {
            let err = load(src).unwrap_err();
            assert!(
                matches!(err, ConfigError::GuardNotCommand { .. }),
                "expected GuardNotCommand for {src:?}, got {err:?}"
            );
        }
    }

    /// The guard's node budget is the shared `MAX_NESTING_DEPTH`: one past it, a
    /// paren nest and a `not` chain each fault as `NestingTooDeep` rather than
    /// recursing the parser (or the tree's `Drop`) off the stack.
    #[test]
    fn a_pathological_guard_expression_hits_the_nesting_backstop() {
        let nest = super::MAX_NESTING_DEPTH + 1;
        let parens = format!(
            r#"workflow w {{ if {}is_file "p"{} {{ break }} }}"#,
            "(".repeat(nest),
            ")".repeat(nest)
        );
        match load(&parens).unwrap_err() {
            ConfigError::NestingTooDeep { limit, .. } => {
                assert_eq!(limit, super::MAX_NESTING_DEPTH)
            }
            other => panic!("expected NestingTooDeep, got {other:?}"),
        }

        let nots = format!(
            r#"workflow w {{ if {}is_file "p" {{ break }} }}"#,
            "not ".repeat(nest)
        );
        match load(&nots).unwrap_err() {
            ConfigError::NestingTooDeep { limit, .. } => {
                assert_eq!(limit, super::MAX_NESTING_DEPTH)
            }
            other => panic!("expected NestingTooDeep, got {other:?}"),
        }
    }

    // ---- ADR-0043 service `autostart` property ---------------------------------

    /// The whole boolean vocabulary [`parse_bool`](crate::settings::parse_bool)
    /// accepts, with the value each token means — shared by the `autostart`,
    /// `persist_runs`, and `stop_on_error` vocabulary tests so the three service bools
    /// cannot drift apart.
    const BOOL_VOCABULARY: [(&str, bool); 8] = [
        ("true", true),
        ("yes", true),
        ("1", true),
        ("on", true),
        ("false", false),
        ("no", false),
        ("0", false),
        ("off", false),
    ];

    /// A service with no `autostart` key defaults to `true` —
    /// byte-for-byte today's always-armed service.
    #[test]
    fn service_without_autostart_defaults_true() {
        let cfg = load(r#"service s { trigger interval { } run { run_cmd "true" } }"#).unwrap();
        assert!(cfg.services[0].autostart);
    }

    /// `autostart` takes the **whole** shared
    /// [`parse_bool`](crate::settings::parse_bool) vocabulary, and each token means
    /// the same bare as quoted — `autostart on` == `autostart "on"`.
    #[test]
    fn autostart_accepts_the_whole_bool_vocabulary_bare_or_quoted() {
        for (token, want) in BOOL_VOCABULARY {
            let bare = format!(
                r#"service s {{ autostart {token}; trigger interval {{ }} run {{ run_cmd "true" }} }}"#
            );
            let quoted = format!(
                r#"service s {{ autostart "{token}"; trigger interval {{ }} run {{ run_cmd "true" }} }}"#
            );
            let bare_v = load(&bare).unwrap().services[0].autostart;
            let quoted_v = load(&quoted).unwrap().services[0].autostart;
            assert_eq!(bare_v, want, "bare {token}");
            assert_eq!(quoted_v, bare_v, "quoted {token} must equal bare");
        }
    }

    /// A non-boolean value and a bare `autostart` with no value
    /// are each a hard load error (`InvalidServiceProp` naming the `autostart` prop),
    /// never a silent default. (A *quoted* boolean like `autostart "true"` is
    /// accepted — see `autostart_accepts_the_whole_bool_vocabulary_bare_or_quoted`.)
    #[test]
    fn autostart_bad_value_is_a_load_error() {
        for (src, value) in [
            (
                r#"service s { autostart maybe trigger interval { } run { run_cmd "true" } }"#,
                "maybe",
            ),
            (
                "service s { autostart\n trigger interval { } run { run_cmd \"true\" } }",
                "",
            ),
        ] {
            match load(src).unwrap_err() {
                ConfigError::InvalidServiceProp {
                    prop, value: got, ..
                } => {
                    assert_eq!(prop, "autostart");
                    assert_eq!(got, value, "for source {src:?}");
                }
                other => panic!("expected InvalidServiceProp for {src:?}, got {other:?}"),
            }
        }
    }

    // ---- service `persist_runs` property ---------------------------------------

    /// A service with no `persist_runs` key defaults to `true` — byte-for-byte
    /// today's always-persisted run.
    #[test]
    fn service_without_persist_runs_defaults_true() {
        let cfg = load(r#"service s { trigger interval { } run { run_cmd "true" } }"#).unwrap();
        assert!(cfg.services[0].persist_runs);
    }

    /// `persist_runs` takes the **whole** shared
    /// [`parse_bool`](crate::settings::parse_bool) vocabulary, and each token means the
    /// same bare as quoted — `persist_runs off` == `persist_runs "off"`.
    #[test]
    fn persist_runs_accepts_the_whole_bool_vocabulary_bare_or_quoted() {
        for (token, want) in BOOL_VOCABULARY {
            let bare = format!(
                r#"service s {{ persist_runs {token}; trigger interval {{ }} run {{ run_cmd "true" }} }}"#
            );
            let quoted = format!(
                r#"service s {{ persist_runs "{token}"; trigger interval {{ }} run {{ run_cmd "true" }} }}"#
            );
            let bare_v = load(&bare).unwrap().services[0].persist_runs;
            let quoted_v = load(&quoted).unwrap().services[0].persist_runs;
            assert_eq!(bare_v, want, "bare {token}");
            assert_eq!(quoted_v, bare_v, "quoted {token} must equal bare");
        }
    }

    /// A non-boolean value and a bare `persist_runs` with no value are each a hard load
    /// error (`InvalidServiceProp` naming the `persist_runs` prop), never a silent
    /// default — matching the `autostart` idiom.
    #[test]
    fn persist_runs_bad_value_is_a_load_error() {
        for (src, value) in [
            (
                r#"service s { persist_runs maybe trigger interval { } run { run_cmd "true" } }"#,
                "maybe",
            ),
            (
                "service s { persist_runs\n trigger interval { } run { run_cmd \"true\" } }",
                "",
            ),
        ] {
            match load(src).unwrap_err() {
                ConfigError::InvalidServiceProp {
                    prop, value: got, ..
                } => {
                    assert_eq!(prop, "persist_runs");
                    assert_eq!(got, value, "for source {src:?}");
                }
                other => panic!("expected InvalidServiceProp for {src:?}, got {other:?}"),
            }
        }
    }

    // ---- service `stop_on_error` property ---------------------------------------

    /// A service with no `stop_on_error` key defaults to `false` — the one service
    /// bool that defaults **off**, so a config that does not name it is byte-for-byte
    /// today's service, whose faulted runs are cosmetic.
    #[test]
    fn service_without_stop_on_error_defaults_false() {
        let cfg = load(r#"service s { trigger interval { } run { run_cmd "true" } }"#).unwrap();
        assert!(!cfg.services[0].stop_on_error);
    }

    /// `stop_on_error` takes the **whole** shared
    /// [`parse_bool`](crate::settings::parse_bool) vocabulary, and each token means the
    /// same bare as quoted — `stop_on_error on` == `stop_on_error "on"`.
    #[test]
    fn stop_on_error_accepts_the_whole_bool_vocabulary_bare_or_quoted() {
        for (token, want) in BOOL_VOCABULARY {
            let bare = format!(
                r#"service s {{ stop_on_error {token}; trigger interval {{ }} run {{ run_cmd "true" }} }}"#
            );
            let quoted = format!(
                r#"service s {{ stop_on_error "{token}"; trigger interval {{ }} run {{ run_cmd "true" }} }}"#
            );
            let bare_v = load(&bare).unwrap().services[0].stop_on_error;
            let quoted_v = load(&quoted).unwrap().services[0].stop_on_error;
            assert_eq!(bare_v, want, "bare {token}");
            assert_eq!(quoted_v, bare_v, "quoted {token} must equal bare");
        }
    }

    /// A non-boolean value and a bare `stop_on_error` with no value are each a hard
    /// load error (`InvalidServiceProp` naming the `stop_on_error` prop), never a silent
    /// default — matching the `autostart` idiom.
    #[test]
    fn stop_on_error_bad_value_is_a_load_error() {
        for (src, value) in [
            (
                r#"service s { stop_on_error maybe trigger interval { } run { run_cmd "true" } }"#,
                "maybe",
            ),
            (
                "service s { stop_on_error\n trigger interval { } run { run_cmd \"true\" } }",
                "",
            ),
        ] {
            match load(src).unwrap_err() {
                ConfigError::InvalidServiceProp {
                    prop, value: got, ..
                } => {
                    assert_eq!(prop, "stop_on_error");
                    assert_eq!(got, value, "for source {src:?}");
                }
                other => panic!("expected InvalidServiceProp for {src:?}, got {other:?}"),
            }
        }
    }

    /// A near-miss spelling is an `UnknownProperty` that *offers* `stop_on_error` —
    /// the key joined `SERVICE_KEYS`, so the shared did-you-mean suggester over that
    /// allowlist finds it within its 2-edit bound.
    #[test]
    fn stop_on_error_is_offered_for_a_near_miss_service_key() {
        let err = load(
            r#"service s { trigger interval { } stop_on_errors true run { run_cmd "true" } }"#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "stop_on_errors");
                assert_eq!(context, "service");
                assert_eq!(suggestion.as_deref(), Some("stop_on_error"));
            }
            other => panic!("expected UnknownProperty, got {other:?}"),
        }
    }

    #[test]
    fn old_steps_key_is_rejected_as_an_unknown_service_key() {
        // ADR-0012 §3: `steps` is a HARD BREAK — removed from the grammar, not an
        // alias. A config still using it fails to load as an unknown service key
        // (the same did-you-mean path that covers every unknown service property).
        let err =
            load(r#"service s { trigger interval { } steps { run_cmd "true" } }"#).unwrap_err();
        match err {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "steps");
                assert_eq!(context, "service");
                // The edit-distance suggester (max 2 edits) finds NO near match for
                // `steps` among the service keys — the nearest (`init`) is 5 edits
                // away — so no did-you-mean is offered. The hard break still stands:
                // `steps` is rejected as an unknown key, which is the contract that
                // matters (ADR-0012 §3).
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-property for `steps`, got {other:?}"),
        }
    }

    #[test]
    fn group_keyword_now_faults_as_an_unknown_property() {
        // ADR-0072 step 6 removed the `group` service key: the namespace is now the
        // sole dashboard bucket. The old keyword is no longer a service key, so it
        // faults as an unknown property with **no** "did you mean …?" hint — no
        // surviving service key is within the near-typo bound of `group`, and per
        // ADR-0069 the parser remembers no former keyword. This is the regression
        // lock for that silence (the precedent is
        // `worktree_keyword_now_faults_as_an_unknown_step`).
        let err = load(r#"service s { trigger interval { } group release }"#).unwrap_err();
        match err {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "group");
                assert_eq!(context, "service");
                assert!(suggestion.is_none(), "no migration hint: {suggestion:?}");
            }
            other => panic!("expected unknown-property for `group`, got {other:?}"),
        }
    }

    #[test]
    fn trigger_body_is_captured_as_generic_settings() {
        let cfg = load(r#"service s { trigger interval { every 10m } }"#).unwrap();
        let trigger = &cfg.services[0].trigger;
        assert_eq!(trigger.kind, "interval");
        assert_eq!(
            trigger.settings.duration("every").unwrap(),
            Duration::from_secs(600)
        );
    }

    #[test]
    fn any_trigger_kind_is_accepted_by_the_grammar() {
        // The grammar validates no trigger kind: an unknown one is a wiring-time
        // error, not a parse error (ADR-0006 §6). Its body is generic settings.
        let cfg = load(r#"service s { trigger ticker { source "x" } }"#).unwrap();
        let trigger = &cfg.services[0].trigger;
        assert_eq!(trigger.kind, "ticker");
        assert_eq!(trigger.settings.scalar("source").unwrap(), "x");
    }

    #[test]
    fn trigger_settings_capture_scalars_and_nested_blocks() {
        let cfg = load(
            r#"
            service s {
              trigger ticker {
                source "addr"
                batch 2
                gap 45s
                on_claim {
                  place "In Progress" { at top }
                }
                on_done {
                  mark_done
                  place "Review" { at bottom }
                }
              }
            }
            "#,
        )
        .unwrap();
        let t = &cfg.services[0].trigger;
        assert_eq!(t.kind, "ticker");
        assert_eq!(t.settings.scalar("source").unwrap(), "addr");
        assert_eq!(t.settings.u32("batch").unwrap(), 2);
        assert_eq!(t.settings.duration("gap").unwrap(), Duration::from_secs(45));

        // A nested block whose entry carries a scalar value AND a block, kept as
        // separate parts (ADR-0007 §2.3 — no `to` fold).
        let on_claim = t.settings.block("on_claim").expect("on_claim is a block");
        assert_eq!(on_claim.scalar("place").unwrap(), "In Progress");
        let place = on_claim.block("place").expect("place carries a block");
        assert!(place.opt_scalar("to").is_none());
        assert_eq!(place.scalar("at").unwrap(), "top");

        // A block carrying a bare flag plus a second value+block entry.
        let on_done = t.settings.block("on_done").expect("on_done is a block");
        assert!(on_done.flag("mark_done"));
        assert_eq!(on_done.scalar("place").unwrap(), "Review");
        let place2 = on_done.block("place").expect("place carries a block");
        assert!(place2.opt_scalar("to").is_none());
        assert_eq!(place2.scalar("at").unwrap(), "bottom");
    }

    // --- the generic agent shell -----------------------------------------------

    #[test]
    fn agent_defaults_when_empty() {
        let cfg = load(r#"agent a { }"#).unwrap();
        let a = &cfg.agents[0];
        assert_eq!(a.name, "a");
        // No `worker` key ⇒ empty worker_kind (the app fills the default later).
        assert_eq!(a.worker_kind, "");
        assert_eq!(a.timeout, Duration::from_secs(3600));
        assert!(a.settings.is_empty());
    }

    #[test]
    fn agent_worker_block_nests_settings_timeout_stays_at_agent_level() {
        let cfg = load(
            r#"
            agent planner {
              timeout 10m
              worker test-worker {
                model sonnet
                effort high
                permission_mode acceptEdits
                skills code/review git/commit
              }
            }
            "#,
        )
        .unwrap();
        let a = &cfg.agents[0];
        assert_eq!(a.name, "planner");
        // The kind word after `worker` becomes the worker kind.
        assert_eq!(a.worker_kind, "test-worker");
        // `timeout` is the typed, core-guaranteed field at the agent level.
        assert_eq!(a.timeout, Duration::from_secs(600));
        assert!(a.settings.opt_scalar("timeout").is_none());
        // The settings tree is sourced from the worker block body, opaque to the core.
        assert_eq!(a.settings.scalar("model").unwrap(), "sonnet");
        assert_eq!(a.settings.scalar("effort").unwrap(), "high");
        assert_eq!(a.settings.scalar("permission_mode").unwrap(), "acceptEdits");
        // `skills` is promoted out of the opaque settings into the typed core field
        // (ADR-0017 §3), exactly as `timeout` is — the settings tree no longer
        // carries it.
        assert!(a.settings.list("skills").is_empty());
        assert!(a.settings.opt_scalar("skills").is_none());
        assert_eq!(
            a.skills,
            vec!["code/review".to_string(), "git/commit".to_string()]
        );
    }

    #[test]
    fn worker_kind_is_optional_with_a_settings_block() {
        // `worker { … }` (no kind word) ⇒ empty kind (the app fills the default
        // later), but the block's settings still populate the tree.
        let cfg = load(r#"agent a { worker { model opus } }"#).unwrap();
        let a = &cfg.agents[0];
        assert_eq!(a.worker_kind, "");
        assert_eq!(a.settings.scalar("model").unwrap(), "opus");
    }

    #[test]
    fn worker_with_no_kind_and_no_block_leaves_kind_and_settings_empty() {
        // A bare `worker` ⇒ default kind, no settings (mirrors `times`/`worktree`'s
        // optional-leading-token idiom).
        let cfg = load("agent a {\n  worker\n}\n").unwrap();
        let a = &cfg.agents[0];
        assert_eq!(a.worker_kind, "");
        assert!(a.settings.is_empty());
    }

    #[test]
    fn worker_kind_without_a_block_is_recorded() {
        // `worker test-worker` (kind, no block) ⇒ the kind is read, settings stay empty.
        let cfg = load("agent a {\n  worker test-worker\n}\n").unwrap();
        let a = &cfg.agents[0];
        assert_eq!(a.worker_kind, "test-worker");
        assert!(a.settings.is_empty());
    }

    #[test]
    fn agent_bad_timeout_falls_back_to_the_default() {
        let cfg = load(r#"agent a { timeout forever }"#).unwrap();
        assert_eq!(cfg.agents[0].timeout, Duration::from_secs(3600));
    }

    /// The agent `timeout` value may be bare or quoted; both parse to the same
    /// `Duration` — `timeout 5m` == `timeout "5m"`.
    #[test]
    fn agent_timeout_accepts_bare_or_quoted() {
        let bare = load(r#"agent a { worker w { }; timeout 5m }"#).unwrap();
        let quoted = load(r#"agent a { worker w { }; timeout "5m" }"#).unwrap();
        assert_eq!(bare.agents[0].timeout, Duration::from_secs(300));
        assert_eq!(quoted.agents[0].timeout, bare.agents[0].timeout);
    }

    /// The `worker` kind may be bare or quoted; both parse to the same stored kind
    /// — `worker claude { … }` == `worker "claude" { … }`.
    #[test]
    fn worker_kind_accepts_bare_or_quoted() {
        let bare = load(r#"agent a { worker claude { model opus } }"#).unwrap();
        let quoted = load(r#"agent a { worker "claude" { model opus } }"#).unwrap();
        assert_eq!(bare.agents[0].worker_kind, "claude");
        assert_eq!(quoted.agents[0].worker_kind, "claude");
    }

    /// A quoted worker kind consumes the `Str` as the kind and still reads the
    /// following block, where it once left the `Str` dangling and misparsed the
    /// block: `worker "claude" { model opus }` keeps both the kind and its settings.
    #[test]
    fn worker_quoted_kind_parses_and_keeps_its_block() {
        let quoted = load(r#"agent a { worker "claude" { model opus } }"#).unwrap();
        let bare = load(r#"agent a { worker claude { model opus } }"#).unwrap();
        assert_eq!(quoted.agents[0].worker_kind, "claude");
        assert_eq!(quoted.agents[0].settings.scalar("model").unwrap(), "opus");
        assert_eq!(quoted.agents[0].worker_kind, bare.agents[0].worker_kind);
        assert_eq!(
            quoted.agents[0].settings.scalar("model"),
            bare.agents[0].settings.scalar("model")
        );
    }

    #[test]
    fn semicolon_separates_entries_on_one_line() {
        // `;` is the inline form of a newline (ADR-0007 §2.2): two settings entries
        // packed on one line read the same as two separate lines.
        let cfg = load(r#"agent a { worker test-worker { model opus; effort high } }"#).unwrap();
        let s = &cfg.agents[0].settings;
        assert_eq!(s.scalar("model").unwrap(), "opus");
        assert_eq!(s.scalar("effort").unwrap(), "high");
    }

    #[test]
    fn space_separated_list_parses_without_commas() {
        // Lists are space-separated argv-style (ADR-0007 §2.1): many atoms ⇒ a list.
        // `skills` is now the typed core field (ADR-0017 §3), so the space-list lands
        // there rather than in the opaque settings tree.
        let cfg =
            load(r#"agent a { worker test-worker { skills code/review git/commit } }"#).unwrap();
        assert_eq!(
            cfg.agents[0].skills,
            vec!["code/review".to_string(), "git/commit".to_string()]
        );
        assert!(cfg.agents[0].settings.list("skills").is_empty());
    }

    #[test]
    fn a_repeated_skills_line_promotes_every_entry() {
        // A list key may be written on several lines, so the promotion into the
        // typed core field takes them all — and leaves nothing behind for the
        // vendor's `reject_unknown` to misreport as an unknown `skills` setting.
        let cfg = load(
            r#"agent a { worker test-worker { model opus
                                              skills "code/review"
                                              skills "git/commit" "docs/adr" } }"#,
        )
        .unwrap();
        let agent = &cfg.agents[0];
        assert_eq!(agent.skills, vec!["code/review", "git/commit", "docs/adr"]);
        assert!(agent.settings.list("skills").is_empty());
        assert!(!agent.settings.has("skills"), "no occurrence survives");
        assert_eq!(agent.settings.scalar("model").unwrap(), "opus");

        // The same at the call site, where `skills` promotes into the typed
        // override field: both lines land there, and the opaque override tree that
        // deep-merges onto the definition carries no `skills` at all.
        let cfg = load(
            r#"agent a { worker test-worker { skills "code/review" } }
               workflow w { run_agent a { worker { skills "x/one"
                                                   skills "y/two" } } }"#,
        )
        .unwrap();
        let Step::RunAgent { over, .. } = &cfg.workflows[0].steps[0] else {
            panic!(
                "expected a run_agent step, got {:?}",
                cfg.workflows[0].steps[0]
            );
        };
        assert_eq!(
            over.skills.as_deref(),
            Some(["x/one".to_string(), "y/two".to_string()].as_slice())
        );
        assert!(!over.worker.has("skills"));
    }

    #[test]
    fn value_and_block_coexist_without_a_fold() {
        // `move_to "Done" { at top }` keeps its scalar value AND its block as
        // separate parts — the old `to` fold is gone (ADR-0007 §2.3).
        let cfg = load(r#"service s { trigger ticker { on_done { move_to "Done" { at top } } } }"#)
            .unwrap();
        let on_done = cfg.services[0]
            .trigger
            .settings
            .block("on_done")
            .expect("on_done is a block");
        assert_eq!(on_done.scalar("move_to").unwrap(), "Done");
        let pos = on_done.block("move_to").expect("move_to carries a block");
        assert!(pos.opt_scalar("to").is_none(), "no `to` key is folded in");
        assert_eq!(pos.scalar("at").unwrap(), "top");
    }

    #[test]
    fn stray_comma_in_a_list_is_a_loud_error() {
        // A comma list is a loud, fixable fault rather than a misparse
        // (ADR-0007 §2.1).
        let err =
            load("agent a {\n  worker test-worker {\n    skills code/review, git/commit\n  }\n}\n")
                .unwrap_err();
        match err {
            ConfigError::StrayComma { line } => assert_eq!(line, 3),
            other => panic!("expected stray-comma, got {other:?}"),
        }
    }

    // --- the sandbox definition + service-level reference (ADR-0008 v1.1) -------

    #[test]
    fn parses_a_top_level_sandbox_def_as_a_generic_policy_tree() {
        // A `sandbox NAME { … }` body is the SAME uniform settings grammar as a
        // trigger/worker body: the core stores it opaque and interprets no policy
        // key (ADR-0008 §3). `network`/`read_only`/`read_write` are intent names,
        // captured as generic scalars/lists, never validated here.
        let cfg = load(
            r#"
            sandbox repo-only {
              network    none
              read_write "/repo"
              read_only  "/usr" "/etc/ssl"
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandboxes.len(), 1);
        let sb = &cfg.sandboxes[0];
        assert_eq!(sb.name, "repo-only");
        // The policy tree is generic settings: a scalar, a one-atom value, a list.
        assert_eq!(sb.policy.scalar("network").unwrap(), "none");
        assert_eq!(sb.policy.scalar("read_write").unwrap(), "/repo");
        assert_eq!(
            sb.policy.list("read_only"),
            vec!["/usr".to_string(), "/etc/ssl".to_string()]
        );
    }

    #[test]
    fn service_sandbox_property_is_a_known_service_key() {
        // The ADR-0015 amendment re-adds the service-level `sandbox NAME` property as
        // strict sugar over an outermost `in_sandbox` (superseding §3's removal): a
        // `sandbox` line inside a service body is a KNOWN key that lowers onto the
        // service, not an unknown property. (The full parse/dup/malformed matrix lives
        // in `service_sandbox_property`.)
        let cfg = load(
            r#"
            sandbox repo-only { network none }
            service s {
              sandbox repo-only
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.services[0].sandbox.as_deref(), Some("repo-only"));
    }

    // --- the `queue` declaration + service-level reference ---------------------

    #[test]
    fn parses_a_bodyless_queue_declaration_with_its_namespace() {
        // `queue NAME` is the one definition kind whose block is OPTIONAL: a bare name is
        // a whole declaration, split into its namespace like every other one (ADR-0072
        // §1). The block it may carry is the width, tested below.
        let cfg = load(
            r#"
            queue heavy
            queue ops::gpu-媒体
            service s {
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        let names: Vec<(&str, &str)> = cfg
            .queues
            .iter()
            .map(|q| (q.name.as_str(), q.namespace.as_str()))
            .collect();
        assert_eq!(names, vec![("heavy", ""), ("ops::gpu-媒体", "ops")]);
        assert_eq!(cfg.queues[0].line, 2);
        assert_eq!(cfg.queues[1].line, 3);
    }

    #[test]
    fn a_queue_declaration_carries_an_optional_parallelism() {
        // The declaration's body is optional and its one key is the lane's width. All
        // three spellings in one config, so the bodyless default cannot drift from the
        // empty-block one: a bare lane, an empty block, and a declared width — the last
        // on a namespaced, non-ASCII name written across lines, since the bag is a block
        // like any other.
        let cfg = load(
            r#"
            queue light
            queue quiet { }
            queue ops::gpu-媒体 {
              parallelism 3
            }
            queue glued{ parallelism "2" }
            service s {
              queue ops::gpu-媒体
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        let lanes: Vec<(&str, usize)> = cfg
            .queues
            .iter()
            .map(|q| (q.name.as_str(), q.parallelism))
            .collect();
        assert_eq!(
            lanes,
            vec![
                ("light", 1),
                ("quiet", 1),
                ("ops::gpu-媒体", 3),
                ("glued", 2),
            ]
        );
        // The declaration's own line is still the header's, not the bag's — that is what
        // the range fault cites.
        assert_eq!(cfg.queues[2].line, 4);
    }

    #[test]
    fn a_repeated_parallelism_is_last_wins() {
        // DECIDE G76's typed-prop half, exactly as a repeated `priority` behaves: each
        // occurrence re-assigns, and no duplicate is rejected.
        let cfg = load(
            r#"
            queue heavy { parallelism 2; parallelism 5 }
            service s {
              queue heavy
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.queues[0].parallelism, 5);
    }

    #[test]
    fn a_bad_queue_parallelism_shape_faults_at_the_parallelism_key() {
        // Shape at parse, mirroring `instances`: a negative number, a word, an
        // un-substituted `@CONST` and a bare `parallelism` with no value at all are each
        // the same fault, carrying the raw text and the KEY's own line — which the
        // fixture writes two lines below the declaration header, so the assertion cannot
        // pass by accident. The range (`33` and up — `0` is a pause, not a fault) is
        // `validate`'s half.
        for (value, expected) in [("-1", "-1"), ("abc", "abc"), ("@N", "@N"), ("", "")] {
            let err = load(&format!(
                "service s {{
  trigger interval {{ }}
  run {{ run_cmd \"true\" }}
}}
queue 媒体-lane {{
  parallelism {value}
}}
"
            ))
            .unwrap_err();
            match err {
                ConfigError::InvalidQueueParallelism {
                    name,
                    value: got,
                    line,
                } => {
                    assert_eq!((name.as_str(), got.as_str()), ("媒体-lane", expected));
                    assert_eq!(
                        line, 6,
                        "`parallelism {value}` faults at its own key's line"
                    );
                }
                other => panic!("expected InvalidQueueParallelism for `{value}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_queue_declaration_bag_rejects_an_unknown_key() {
        // The declaration bag takes the same lenient record-then-reject path the
        // reference bag does, against its OWN key list: `capacity` — the spelling this
        // block used to be a hard `takes no block` fault for — is now an ordinary
        // unknown property with the `queue` context, and `paralelism` earns the
        // did-you-mean the one-edit bound buys.
        for (key, hint) in [("paralelism", Some("parallelism")), ("capacity", None)] {
            let err = load(&format!(
                "queue heavy {{ {key} 4 }}
service s {{
  trigger interval {{ }}
  run {{ run_cmd \"true\" }}
}}
"
            ))
            .unwrap_err();
            match err {
                ConfigError::UnknownProperty {
                    key: got,
                    line,
                    context,
                    suggestion,
                    ..
                } => {
                    assert_eq!((got.as_str(), context.as_str()), (key, "queue"));
                    assert_eq!(line, 1);
                    assert_eq!(suggestion.as_deref(), hint, "`{key}`");
                }
                other => panic!("expected UnknownProperty for `{key}`, got {other:?}"),
            }
        }
        // And the fault is the only one collected: the bag is a block like any other, so
        // the service that follows still parses.
        let outcome = ConfigLoader::builder()
            .loader(MemoryLoader::new().with(
                "afkd.conf",
                "queue heavy { capacity 4 }\nservice s {\n  trigger interval { }\n  run { run_cmd \"true\" }\n}\n",
            ))
            .root("afkd.conf")
            .load_collecting();
        assert_eq!(
            outcome.errors.len(),
            1,
            "the bag's recovery landed somewhere else: {:?}",
            outcome.errors
        );
    }

    #[test]
    fn a_queue_declaration_block_on_the_next_line_is_still_a_top_level_brace() {
        // The brace is looked for WITHOUT skipping separators, the reference bag's rule
        // verbatim: a `{` on the next line is a top-level brace, not this lane's body.
        let err = load(
            "queue heavy
{ parallelism 2 }
service s {
  trigger interval { }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 2 }),
            "got {err:?}"
        );
    }

    #[test]
    fn service_queue_property_is_a_known_service_key() {
        // A `queue` line inside a service body is a KNOWN key that lowers onto the
        // service (it is not an unknown property), and the value is read through the
        // shared operand reader, so bare and quoted spellings both land.
        let cfg = load(
            r#"
            queue heavy
            queue 媒体-lane
            service bare {
              queue heavy
              trigger interval { }
              run { run_cmd "true" }
            }
            service quoted {
              queue "媒体-lane"
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            cfg.services[0].queue,
            Some(QueueRef {
                name: "heavy".into(),
                priority: QueuePriority::Normal,
            })
        );
        assert_eq!(
            cfg.services[1].queue,
            Some(QueueRef {
                name: "媒体-lane".into(),
                priority: QueuePriority::Normal,
            })
        );
    }

    #[test]
    fn every_written_form_of_the_queue_reference_lowers_to_its_level() {
        // The bag is optional, an empty bag is
        // well-formed, the value is bare-or-quoted like every other prop value, and a
        // repeated `priority` is last-wins (DECIDE G76's typed-prop half). The bare and
        // empty-bag rows are the compatibility claim — today's configs mean exactly what
        // they meant — and they are the reason the default is asserted rather than
        // assumed.
        for (reference, expected) in [
            ("queue 媒体-lane", QueuePriority::Normal),
            ("queue 媒体-lane { }", QueuePriority::Normal),
            ("queue 媒体-lane { priority normal }", QueuePriority::Normal),
            ("queue 媒体-lane { priority high }", QueuePriority::High),
            ("queue 媒体-lane { priority low }", QueuePriority::Low),
            (
                r#"queue "媒体-lane" { priority "low" }"#,
                QueuePriority::Low,
            ),
            // Last wins, like `run_cmd`'s typed props.
            (
                "queue 媒体-lane { priority low; priority high }",
                QueuePriority::High,
            ),
            // The bag may be written across lines — only its OPENING brace has to be on
            // the reference's line.
            (
                "queue 媒体-lane {
                priority high
              }",
                QueuePriority::High,
            ),
        ] {
            let cfg = load(&format!(
                r#"
            queue 媒体-lane
            service s {{
              {reference}
              trigger interval {{ }}
              run {{ run_cmd "true" }}
            }}
            "#
            ))
            .unwrap_or_else(|e| panic!("`{reference}` should load: {e:?}"));
            assert_eq!(
                cfg.services[0].queue,
                Some(QueueRef {
                    name: "媒体-lane".into(),
                    priority: expected,
                }),
                "`{reference}`"
            );
        }
    }

    #[test]
    fn a_queue_bag_naming_no_level_faults_at_the_priority_key() {
        // A word that is not a level, a number (a rank is not a level), an
        // un-substituted `@CONST` (the level is parsed here, not const-resolved), and a
        // bare `priority` with no value at all. Each is sited at the `priority` key's
        // OWN line — which the fixture writes two lines below the `queue` key, so the
        // assertion cannot pass by accident.
        for (value, expected) in [
            ("medium", "medium"),
            ("2", "2"),
            ("@LEVEL", "@LEVEL"),
            ("", ""),
        ] {
            let err = load(&format!(
                "queue heavy
service s {{
  trigger interval {{ }}
  run {{ run_cmd \"true\" }}
  queue heavy {{
    priority {value}
  }}
}}
"
            ))
            .unwrap_err();
            match err {
                ConfigError::InvalidQueuePriority { value: got, line } => {
                    assert_eq!(got, expected, "`priority {value}`");
                    assert_eq!(line, 6, "`priority {value}` faults at its own key's line");
                }
                other => panic!("expected InvalidQueuePriority for `{value}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_unknown_key_in_a_queue_bag_is_the_shared_unknown_property_fault() {
        // The bag takes the `run_cmd` bag's lenient record-then-reject path, so an
        // undeclared key surfaces as the shared `UnknownProperty` with the `queue`
        // context — not as a level fault, and not silently. The hint is the shared
        // `suggest::nearest`'s, bound and all: a one-edit slip earns one, and the
        // four-edit abbreviation `prio` earns none rather than a guess.
        for (key, hint) in [("priorty", Some("priority")), ("prio", None)] {
            let err = load(&format!(
                "queue heavy
service s {{
  queue heavy {{ {key} low }}
  trigger interval {{ }}
  run {{ run_cmd \"true\" }}
}}
"
            ))
            .unwrap_err();
            match err {
                ConfigError::UnknownProperty {
                    key: got,
                    line,
                    context,
                    suggestion,
                    ..
                } => {
                    assert_eq!((got.as_str(), context.as_str()), (key, "queue"));
                    assert_eq!(line, 3);
                    assert_eq!(suggestion.as_deref(), hint, "`{key}`");
                }
                other => panic!("expected UnknownProperty for `{key}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_queue_bag_on_the_next_line_is_still_an_unexpected_brace() {
        // The bag is detected on a bare SAME-LINE `{`, the `run_cmd`/`run_agent` rule
        // verbatim: a `Newline` token intervenes otherwise, so the service body loop
        // meets the brace and faults exactly as it does today. Unchanged by the bag.
        let err = load(
            "queue heavy
service s {
  queue heavy
  { priority high }
  trigger interval { }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 4 }),
            "got {err:?}"
        );
    }

    #[test]
    fn a_queue_bag_with_no_lane_name_is_still_the_missing_operand_fault() {
        // The name is still required: a bag alone is not a lane. `read_opt_value` stops
        // at the `{`, so this is byte-for-byte the absent-operand `InvalidServiceProp`
        // a bare `queue` line already yields.
        let err = load(
            "queue heavy
service s {
  queue { priority low }
  trigger interval { }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap_err();
        match err {
            ConfigError::InvalidServiceProp { prop, value, line } => {
                assert_eq!((prop, value.as_str(), line), ("queue", "", 3));
            }
            other => panic!("expected InvalidServiceProp, got {other:?}"),
        }
    }

    #[test]
    fn an_unclosed_queue_bag_reports_its_opening_line() {
        // The bag's own EOF arm, keyed on the brace's line rather than the service's.
        let err = load(
            "queue heavy
service s {
  queue heavy { priority high
",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedBlock { line: 3 }),
            "got {err:?}"
        );
    }

    #[test]
    fn a_queue_key_with_no_operand_is_an_invalid_service_prop() {
        // The `sandbox` arm's absent-operand rule, verbatim: only a truly-missing
        // operand (newline/`;`/`}`/EOF) faults.
        let err = load(
            "queue heavy
service s {
  queue
  trigger interval { }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap_err();
        match err {
            ConfigError::InvalidServiceProp { prop, line, .. } => {
                assert_eq!(prop, "queue");
                assert_eq!(line, 3);
            }
            other => panic!("expected InvalidServiceProp, got {other:?}"),
        }
    }

    #[test]
    fn a_second_queue_key_on_one_service_is_a_duplicate() {
        // One lane per service: a repeated `queue` line is recorded like a repeated
        // `sandbox`/`trigger` and rejected as a `DuplicateBlock` naming both lines.
        let err = load(
            "queue heavy
queue light
service s {
  queue heavy
  queue light
  trigger interval { }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateBlock {
                keyword,
                owner,
                name,
                first_line,
                second_line,
            } => {
                assert_eq!(
                    (keyword.as_str(), owner.as_str(), name.as_str()),
                    ("queue", "service", "s")
                );
                assert_eq!((first_line, second_line), (4, 5));
            }
            other => panic!("expected DuplicateBlock, got {other:?}"),
        }
    }

    // --- every core property is single-instance ----------------------------------
    //
    // A repeated service/agent key used to keep the **last** occurrence in silence
    // for nine of the fourteen service keys (and agent `timeout`), the exact
    // opposite of the `trigger`/`sandbox`/`queue`/`icon` half, which faulted. The
    // rule now has one spelling (`Parser::claim_key`) and holds for every key:
    // first wins, every repeat is a `DuplicateBlock`.

    /// The statement each service key is exercised with, paired with whatever
    /// top-level declaration its operand resolves against. Realistic operands (an
    /// absolute path, a wide-glyph icon, a non-empty step body) rather than
    /// placeholders, so the table also stands in for the shapes the arms parse.
    const SERVICE_KEY_CASES: &[(&str, &str, &str)] = &[
        ("work_dir", "work_dir \"/srv/媒体\"", ""),
        ("trigger", "trigger interval { every \"1h\" }", ""),
        ("run", "run { run_cmd \"make ingest\" }", ""),
        ("init", "init { run_cmd \"mkdir -p /srv/媒体\" }", ""),
        ("cleanup", "cleanup { run_cmd \"make clean\" }", ""),
        ("env", "env { MEDIA_ROOT \"/srv/媒体\" }", ""),
        ("autostart", "autostart no", ""),
        ("persist_runs", "persist_runs no", ""),
        ("stop_on_error", "stop_on_error yes", ""),
        (
            "sandbox",
            "sandbox tight",
            "sandbox tight { read_write \"/srv/媒体\" }",
        ),
        ("queue", "queue heavy", "queue heavy"),
        ("instances", "instances 4", ""),
        ("icon", "icon \"🎬\"", ""),
        (
            "description",
            "description \"mails the daily listing summary\"",
            "",
        ),
    ];

    /// A service writing `stmt` twice, on lines 2 and 3, with whichever of
    /// `trigger`/`run` the statement does not itself supply appended after them.
    fn service_repeating(key: &str, stmt: &str, decls: &str) -> String {
        let mut src = format!("service 媒体-ingest {{\n  {stmt}\n  {stmt}\n");
        if key != "trigger" {
            src.push_str("  trigger interval { every \"1h\" }\n");
        }
        if key != "run" {
            src.push_str("  run { run_cmd \"true\" }\n");
        }
        src.push_str("}\n");
        src.push_str(decls);
        src.push('\n');
        src
    }

    /// Every one of the fourteen service keys faults on its repeat, naming the
    /// definition, the property, the line that first set it and the line that
    /// repeated it. The set-equality guard makes a fifteenth key join the table.
    #[test]
    fn every_single_instance_service_key_faults_on_its_repeat() {
        let covered: BTreeSet<&str> = SERVICE_KEY_CASES.iter().map(|(key, ..)| *key).collect();
        assert_eq!(
            covered,
            super::SERVICE_KEYS.iter().copied().collect::<BTreeSet<_>>(),
            "every service key is single-instance, so every one needs a case"
        );
        for (key, stmt, decls) in SERVICE_KEY_CASES {
            let err = load(&service_repeating(key, stmt, decls)).unwrap_err();
            match err {
                ConfigError::DuplicateBlock {
                    keyword,
                    owner,
                    name,
                    first_line,
                    second_line,
                } => assert_eq!(
                    (
                        keyword.as_str(),
                        owner.as_str(),
                        name.as_str(),
                        first_line,
                        second_line
                    ),
                    (*key, "service", "媒体-ingest", 2, 3),
                    "repeated `{key}`"
                ),
                other => panic!("expected DuplicateBlock for `{key}`, got {other:?}"),
            }
        }
    }

    /// Both agent keys fault on their repeat, on the same rule and with the same
    /// drift guard — `timeout` used to take the last duration in silence.
    #[test]
    fn both_agent_keys_fault_on_their_repeat() {
        let cases: &[(&str, &str)] = &[
            ("timeout", "timeout 45m"),
            ("worker", "worker claude { model \"claude-opus-5\" }"),
        ];
        let covered: BTreeSet<&str> = cases.iter().map(|(key, _)| *key).collect();
        assert_eq!(
            covered,
            super::AGENT_KEYS.iter().copied().collect::<BTreeSet<_>>(),
            "every agent key is single-instance, so every one needs a case"
        );
        for (key, stmt) in cases {
            let mut src = format!("agent 媒体-tagger {{\n  {stmt}\n  {stmt}\n");
            if *key != "worker" {
                src.push_str("  worker claude { }\n");
            }
            src.push_str("}\n");
            let err = load(&src).unwrap_err();
            match err {
                ConfigError::DuplicateBlock {
                    keyword,
                    owner,
                    name,
                    first_line,
                    second_line,
                } => assert_eq!(
                    (
                        keyword.as_str(),
                        owner.as_str(),
                        name.as_str(),
                        first_line,
                        second_line
                    ),
                    (*key, "agent", "媒体-tagger", 2, 3),
                    "repeated `{key}`"
                ),
                other => panic!("expected DuplicateBlock for `{key}`, got {other:?}"),
            }
        }
    }

    /// The **first** occurrence is the one kept — which is what makes the
    /// diagnostic's "first at line N" true — and every repeat is recorded against
    /// it, so a key written three times yields two findings, not one.
    #[test]
    fn a_thrice_declared_property_keeps_the_first_and_records_each_repeat() {
        let outcome = load_collecting(
            "service 媒体-ingest {
  work_dir \"/srv/first\"
  work_dir \"/srv/second\"
  work_dir \"/srv/third\"
  trigger interval { every \"1h\" }
  run { run_cmd \"true\" }
}
",
        );
        let lines: Vec<(usize, usize)> = outcome
            .errors
            .iter()
            .filter_map(|f| match &f.error {
                ConfigError::DuplicateBlock {
                    keyword,
                    first_line,
                    second_line,
                    ..
                } if keyword == "work_dir" => Some((*first_line, *second_line)),
                _ => None,
            })
            .collect();
        // Both repeats point back at occurrence #1 — no dedupe, no chaining.
        assert_eq!(lines, vec![(2, 3), (2, 4)]);
        assert!(
            outcome.config.is_none(),
            "a duplicated property does not lower: {:?}",
            outcome.errors
        );
    }

    /// It is now a duplicate property fault; the sanctioned form is one block
    /// with every binding in it.
    #[test]
    fn a_second_env_block_is_a_duplicate_not_a_silent_replacement() {
        let err = load(
            "service 媒体-ingest {
  env { ALPHA \"1\" }
  env { BETA \"2\" }
  trigger interval { every \"1h\" }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateBlock {
                keyword,
                first_line,
                second_line,
                ..
            } => assert_eq!((keyword.as_str(), first_line, second_line), ("env", 2, 3)),
            other => panic!("expected DuplicateBlock, got {other:?}"),
        }
        // The positive control: the same bindings written the sanctioned way load,
        // in source order, values and all — a wide-glyph literal, a value carrying
        // spaces, and an empty value.
        let cfg = load(
            "service 媒体-ingest {
  env {
    ALPHA \"1\"
    MEDIA_LABEL \"媒体 ✓ ingest\"
    EMPTY \"\"
    BETA \"2\"
  }
  trigger interval { every \"1h\" }
  run { run_cmd \"true\" }
}
",
        )
        .unwrap();
        let bindings: Vec<(&str, &str)> = cfg.services[0]
            .env
            .iter()
            .map(|b| (b.name.as_str(), b.value.as_str()))
            .collect();
        assert_eq!(
            bindings,
            vec![
                ("ALPHA", "1"),
                ("MEDIA_LABEL", "媒体 ✓ ingest"),
                ("EMPTY", ""),
                ("BETA", "2"),
            ]
        );
    }

    /// The no-regression half: a service declaring each of the fourteen keys
    /// **once** lowers exactly as before — bare and quoted operands, an absolute
    /// `work_dir`, non-empty lifecycle bodies, a resolved sandbox and queue.
    #[test]
    fn a_service_declaring_every_key_once_lowers_unchanged() {
        let cfg = load(
            "queue heavy
sandbox tight { read_write \"/srv/媒体\" }
service 媒体-ingest {
  work_dir \"/srv/媒体\"
  trigger interval { every \"1h\" }
  init { run_cmd \"mkdir -p /srv/媒体\" }
  run { run_cmd \"make ingest\" }
  cleanup { run_cmd \"make clean\" }
  env { MEDIA_ROOT \"/srv/媒体\" }
  autostart no
  persist_runs no
  stop_on_error yes
  sandbox tight
  queue heavy
  instances 2
  icon \"🎬\"
  description \"ingests the 媒体 drop into the catalogue\"
}
",
        )
        .unwrap();
        // `instances 2` mints copies `.0` and `.1`; copy 0 carries the lowered fields.
        let svc = &cfg.services[0];
        assert_eq!(svc.name, "媒体-ingest.0");
        assert_eq!(svc.root, PathBuf::from("/srv/媒体"));
        assert_eq!(svc.init.len(), 1);
        assert_eq!(svc.on_trigger.len(), 1);
        assert_eq!(svc.cleanup.len(), 1);
        assert_eq!(
            svc.env
                .iter()
                .map(|b| (b.name.as_str(), b.value.as_str()))
                .collect::<Vec<_>>(),
            // The authored binding, plus the pair `instances` expansion injects.
            vec![
                ("MEDIA_ROOT", "/srv/媒体"),
                ("AFKD_INSTANCE", "0"),
                ("AFKD_INSTANCE_COUNT", "2"),
            ]
        );
        assert!(!svc.autostart);
        assert!(!svc.persist_runs);
        assert!(svc.stop_on_error);
        assert_eq!(svc.sandbox.as_deref(), Some("tight"));
        assert_eq!(
            svc.queue,
            Some(QueueRef {
                name: "heavy".into(),
                priority: QueuePriority::Normal,
            })
        );
        assert_eq!(svc.icon, "🎬");
        assert_eq!(svc.description, "ingests the 媒体 drop into the catalogue");
        assert_eq!(cfg.services.len(), 2, "instances 2 mints one sibling");
    }

    // --- structural parse faults (one per oracle category) ---------------------

    #[test]
    fn unclosed_block_reports_opening_line() {
        let err = load("workflow hello {\n  run_cmd \"true\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnclosedBlock { line: 1 }));
    }

    #[test]
    fn extra_closing_brace_is_unexpected() {
        let err = load("workflow hello {\n  run_cmd \"true\"\n}\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnexpectedBrace { line: 4 }));
    }

    #[test]
    fn unclosed_env_block_reports_its_opening_line() {
        // The `env { … }` sub-parser has its own unclosed-block arm keyed on the
        // block's opening line (not the outer service block's).
        let err = load("service s {\n  trigger interval { }\n  env {\n    FOO bar\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnclosedBlock { line: 3 }));
    }

    #[test]
    fn a_stray_comma_in_an_env_block_is_rejected() {
        let err =
            load("service s {\n  trigger interval { }\n  env {\n    ,\n  }\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::StrayComma { line: 4 }));
    }

    #[test]
    fn a_stray_brace_in_an_env_block_is_unexpected() {
        let err =
            load("service s {\n  trigger interval { }\n  env {\n    { }\n  }\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnexpectedBrace { line: 4 }));
    }

    #[test]
    fn unclosed_run_cmd_prop_bag_reports_its_opening_line() {
        let err = load("workflow w {\n  run_cmd \"x\" {\n    timeout 5s\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnclosedBlock { line: 2 }));
    }

    #[test]
    fn a_stray_token_in_a_run_cmd_prop_bag_is_unexpected() {
        let err = load("workflow w {\n  run_cmd \"x\" {\n    ,\n  }\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnexpectedBrace { line: 3 }));
    }

    #[test]
    fn unclosed_bool_prop_bag_reports_its_opening_line() {
        // `delete_dir`'s boolean prop bag (`force`) has its own unclosed-block arm.
        let err = load("workflow w {\n  delete_dir \"d\" {\n    force true\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnclosedBlock { line: 2 }));
    }

    #[test]
    fn a_stray_token_in_a_bool_prop_bag_is_unexpected() {
        let err = load("workflow w {\n  delete_dir \"d\" {\n    ,\n  }\n}\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnexpectedBrace { line: 3 }));
    }

    #[test]
    fn unknown_definition_kind_is_reported() {
        let err = load("gadget thing {\n  foo bar\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownDefinitionKind {
                word,
                line,
                suggestion,
            } => {
                assert_eq!(word, "gadget");
                assert_eq!(line, 1);
                // "gadget" is nowhere near a real kind — no speculative guess.
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown definition kind, got {other:?}"),
        }
    }

    #[test]
    fn unknown_definition_kind_suggests_a_near_miss() {
        let err = load("agnet a { }\n").unwrap_err();
        match err {
            ConfigError::UnknownDefinitionKind { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("agent"));
            }
            other => panic!("expected unknown definition kind, got {other:?}"),
        }
    }

    #[test]
    fn unexpected_top_level_statement_is_reported() {
        let err = load("frobnicate\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnexpectedTopLevel { .. }));
    }

    #[test]
    fn unknown_step_is_reported() {
        let err = load("workflow w {\n  flibbertigibbet foo\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep {
                word,
                line,
                suggestion,
                ..
            } => {
                assert_eq!(word, "flibbertigibbet");
                assert_eq!(line, 2);
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    #[test]
    fn unknown_step_suggests_a_near_miss() {
        let err = load("workflow w {\n  run_agnt foo\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some("run_agent"));
            }
            other => panic!("expected unknown-step, got {other:?}"),
        }
    }

    #[test]
    fn deeply_nested_blocks_fault_cleanly_instead_of_overflowing() {
        // Construct input just past the limit — a BOUNDED, tiny string (a couple
        // hundred braces), never the ~60k that would actually overflow the stack.
        // The workflow body counts as one level, so `MAX_NESTING_DEPTH` nested
        // `times` blocks already crosses the limit; go a little past to be sure.
        let nest = super::MAX_NESTING_DEPTH + 1;
        let mut src = String::from("workflow w {\n");
        for _ in 0..nest {
            src.push_str("times 1 {\n");
        }
        src.push_str("run_cmd \"true\"\n");
        for _ in 0..nest {
            src.push_str("}\n");
        }
        src.push_str("}\n");

        let err = load(&src).unwrap_err();
        match err {
            ConfigError::NestingTooDeep { limit, .. } => {
                assert_eq!(limit, super::MAX_NESTING_DEPTH);
            }
            other => panic!("expected nesting-too-deep, got {other:?}"),
        }
    }

    // --- additional parse-fault and edge-case coverage -------------------------

    #[test]
    fn include_accepts_a_bare_word_target() {
        // A bare-word operand yields the same target the quoted form does;
        // both read through `read_value` like the path verbs. Parses at the grammar
        // level (not `load`) to avoid the resolve walk needing the referenced file.
        let only_include = |src: &str| {
            let parsed = super::parse(&crate::lexer::lex(src)).expect("valid");
            assert_eq!(parsed.items.len(), 1, "expected a single item");
            match &parsed.items[0] {
                super::Item::Include { target, .. } => target.clone(),
                _ => panic!("expected an include item"),
            }
        };
        assert_eq!(only_include("include afkd.conf\n"), "afkd.conf");
        assert_eq!(only_include("include \"afkd.conf\"\n"), "afkd.conf");
        // A dangling `include` at EOF now yields an empty target (mirrors `run_cmd
        // ""`); the empty target fails later at resolve, not at parse.
        assert_eq!(only_include("include\n"), String::new());
    }

    #[test]
    fn an_include_directive_is_recognized_and_resolved() {
        // The grammar defers `include "x"` to the resolve walk; a present target
        // splices the referenced file's definitions in at the reference point.
        let loader = MemoryLoader::new()
            .with(
                "afkd.conf",
                "include \"more.conf\"\nworkflow w { run_cmd \"a\" }\n",
            )
            .with("more.conf", "workflow other { run_cmd \"b\" }\n");
        let cfg = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap();
        let names: Vec<&str> = cfg.workflows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["other", "w"]);
    }

    #[test]
    fn service_body_with_a_stray_brace_is_unexpected() {
        // A `{` where a service property key was expected is an UnexpectedBrace
        // (the service-body `_ =>` arm).
        let err = load("service s {\n  { }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 2 }),
            "got {err:?}"
        );
    }

    #[test]
    fn service_unclosed_at_eof_reports_the_opening_line() {
        // EOF inside a service body reports the unclosed block at its open brace.
        let err = load("service s {\n  work_dir \"/x\"\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedBlock { line: 1 }),
            "got {err:?}"
        );
    }

    #[test]
    fn agent_body_with_a_stray_brace_is_unexpected() {
        // A `{` where an agent property key was expected is an UnexpectedBrace.
        let err = load("agent a {\n  { }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 2 }),
            "got {err:?}"
        );
    }

    #[test]
    fn agent_unclosed_at_eof_reports_the_opening_line() {
        let err = load("agent a {\n  timeout 5m\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedBlock { line: 1 }),
            "got {err:?}"
        );
    }

    #[test]
    fn trigger_without_a_kind_word_faults() {
        // `trigger { … }` (a brace where the kind word should be) is an
        // UnexpectedBrace at the brace line.
        let err = load("service s {\n  trigger { }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 2 }),
            "got {err:?}"
        );
    }

    #[test]
    fn trigger_at_end_of_input_faults() {
        // `trigger` as the very last token (no kind, EOF) is an UnexpectedTopLevel.
        let err = load("service s {\n  trigger").unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::UnexpectedTopLevel { .. } | ConfigError::UnclosedBlock { .. }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn settings_block_unclosed_at_eof_is_reported() {
        // EOF inside a trigger settings block reports the unclosed block.
        let err = load("service s {\n  trigger interval {\n    every 1h\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedBlock { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn settings_block_with_a_stray_brace_is_unexpected() {
        // A nested `{` where a settings key was expected is an UnexpectedBrace.
        let err = load("agent a {\n  worker w {\n    { }\n  }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 3 }),
            "got {err:?}"
        );
    }

    #[test]
    fn settings_block_stray_comma_where_a_key_is_expected() {
        // A `,` where a settings entry key was expected is a StrayComma (distinct
        // from a comma inside a value list).
        let err = load("agent a {\n  worker w {\n    , model opus\n  }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::StrayComma { line: 3 }),
            "got {err:?}"
        );
    }

    #[test]
    fn settings_block_nesting_too_deep_faults_cleanly() {
        // Deeply nested settings blocks fault with NestingTooDeep rather than
        // overflowing the stack — the settings-block depth guard (mirrors the
        // step-body guard). One worker block plus MAX nested blocks crosses it.
        let nest = super::MAX_NESTING_DEPTH + 1;
        let mut src = String::from("agent a {\n  worker w {\n");
        for _ in 0..nest {
            src.push_str("k {\n");
        }
        for _ in 0..nest {
            src.push_str("}\n");
        }
        src.push_str("  }\n}\n");
        let err = load(&src).unwrap_err();
        match err {
            ConfigError::NestingTooDeep { limit, .. } => {
                assert_eq!(limit, super::MAX_NESTING_DEPTH);
            }
            other => panic!("expected nesting-too-deep, got {other:?}"),
        }
    }

    #[test]
    fn step_body_with_a_non_word_lead_is_an_unknown_step() {
        // A `{` (or other non-word) where a step was expected in a body is an
        // UnknownStep carrying that token's describe (the `parse_steps_body`
        // non-word arm).
        let err = load("workflow w {\n  { }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep {
                word,
                line,
                suggestion,
                ..
            } => {
                assert_eq!(word, "{");
                assert_eq!(line, 2);
                assert_eq!(suggestion, None);
            }
            other => panic!("expected UnknownStep, got {other:?}"),
        }
    }

    #[test]
    fn times_without_a_count_defaults_to_one() {
        // `times { … }` (no leading count word) defaults to one pass — the
        // optional-leading-token idiom.
        let cfg = load("workflow w {\n  times { run_cmd \"x\" }\n}\n").unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::Repeat { times, body } => {
                assert_eq!(*times, 1);
                assert_eq!(body.len(), 1);
            }
            other => panic!("expected times, got {other:?}"),
        }
    }

    #[test]
    fn run_agent_override_unclosed_at_eof_is_reported() {
        // EOF inside a `run_agent { … }` override block reports the unclosed block.
        let err = load("workflow w {\n  run_agent a {\n    prompt \"go\"\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedBlock { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn run_agent_override_with_a_stray_brace_is_unexpected() {
        // A `{` where an override key was expected is an UnexpectedBrace.
        let err = load("workflow w {\n  run_agent a {\n    { }\n  }\n}\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { line: 3 }),
            "got {err:?}"
        );
    }

    #[test]
    fn bare_worker_override_with_no_block_contributes_no_settings() {
        // `run_agent a { worker }` — a bare `worker` override (no kind, no block)
        // is accepted and contributes an empty worker tree (the `_ => Ok(default)`
        // arm of the override worker parse). Followed by `}` so `worker` has no
        // block on its line.
        let cfg =
            load("agent a { worker k { } }\nworkflow w {\n  run_agent a {\n    worker\n  }\n}\n")
                .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent { over, .. } => {
                assert!(over.worker.is_empty());
                assert!(!over.retunes());
            }
            other => panic!("expected run_agent, got {other:?}"),
        }
    }

    // =========================================================================
    // Variant-form characterization (task categories A–N): pin how brace
    // placement/spacing, semicolons, gluing, empty blocks, comments, prop-bags,
    // durations, lists, and the error cases parse today, so a future lexer/grammar
    // refactor cannot silently change them. Table-driven wherever a shape repeats.
    // =========================================================================

    /// The steps of the single workflow `w` whose body is `body`, kept on one line
    /// so every step's source line is 1 (spacing variants stay line-invariant).
    ///
    /// The two agents these bodies call are defined ahead of the workflow — a step
    /// reference resolves at load ([`crate::validate`]), so the frame carries what the
    /// fragment names, on the same line to keep the line-1 property. `run_workflow w`
    /// is a self-reference to the wrapper and needs nothing.
    fn steps(body: &str) -> Vec<Step> {
        let frame = "agent a { worker k { } } agent planner { worker k { } }";
        load(&format!("{frame} workflow w {{ {body} }}"))
            .unwrap_or_else(|e| panic!("body {body:?} failed to load: {e:?}"))
            .workflows[0]
            .steps
            .clone()
    }

    /// Which brace-adjacent whitespace a spacing variant edits. Every edit is pure
    /// whitespace next to a `{`/`}`, so a well-formed source parses identically
    /// under all of them (none of the test sources place a brace inside a string).
    #[derive(Clone, Copy)]
    enum BraceWs {
        /// Drop the space directly before a `{`.
        NoBefore,
        /// Drop the space directly after a `{` and directly before a `}`.
        NoInner,
        /// Drop all three (fully glued).
        Glued,
        /// Widen each brace-adjacent space to several spaces.
        Extra,
        /// Turn each brace-adjacent space into a tab.
        Tabs,
    }

    /// Rewrite the brace-adjacent whitespace of `s` per `mode` (a pure whitespace
    /// edit around `{`/`}`), leaving newlines and non-adjacent spaces untouched so
    /// source lines — and therefore every `line` field — are preserved.
    fn edit_brace_ws(s: &str, mode: BraceWs) -> String {
        let chars: Vec<char> = s.chars().collect();
        let mut out = String::new();
        for (i, &c) in chars.iter().enumerate() {
            if c == ' ' {
                let prev = i.checked_sub(1).and_then(|j| chars.get(j)).copied();
                let next = chars.get(i + 1).copied();
                let before_open = next == Some('{');
                let after_open = prev == Some('{');
                let before_close = next == Some('}');
                let brace_adjacent =
                    matches!(prev, Some('{') | Some('}')) || matches!(next, Some('{') | Some('}'));
                match mode {
                    BraceWs::NoBefore if before_open => continue,
                    BraceWs::NoInner if after_open || before_close => continue,
                    BraceWs::Glued if before_open || after_open || before_close => continue,
                    BraceWs::Extra if brace_adjacent => {
                        out.push_str("   ");
                        continue;
                    }
                    BraceWs::Tabs if brace_adjacent => {
                        out.push('\t');
                        continue;
                    }
                    _ => {}
                }
            }
            out.push(c);
        }
        out
    }

    /// Assert all six brace-spacing variants of `canonical` (which uses a single
    /// space on each side of every `{`/`}`) parse to the identical [`Config`]. The
    /// row label names any failing variant.
    fn assert_spacing_invariant(canonical: &str) {
        let variants = [
            ("baseline", canonical.to_string()),
            (
                "no-space-before",
                edit_brace_ws(canonical, BraceWs::NoBefore),
            ),
            ("no-inner", edit_brace_ws(canonical, BraceWs::NoInner)),
            ("fully-glued", edit_brace_ws(canonical, BraceWs::Glued)),
            ("extra-spaces", edit_brace_ws(canonical, BraceWs::Extra)),
            ("tabs", edit_brace_ws(canonical, BraceWs::Tabs)),
        ];
        let base = load(&variants[0].1)
            .unwrap_or_else(|e| panic!("baseline {:?} failed: {e:?}", variants[0].1));
        for (label, src) in &variants[1..] {
            let got =
                load(src).unwrap_or_else(|e| panic!("variant `{label}` {src:?} failed: {e:?}"));
            assert_eq!(
                got, base,
                "variant `{label}` ({src:?}) differs from baseline"
            );
        }
    }

    // --- A. brace placement / spacing ------------------------------------------

    /// A1–A6, A10–A12, A14: for every block-taking construct, all six brace-spacing
    /// variants parse to the same AST. Grouped by structural shape (bare-guard /
    /// value+block / two-block / operand+bag), each construct on one line so the
    /// variants stay line-invariant. Constructs needing a referenced definition
    /// (`in_sandbox`, `run_agent`) carry it inline.
    #[test]
    fn brace_spacing_is_invariant_across_every_block_construct() {
        let constructs = [
            // bare-guard block
            r#"workflow w { if is_file "p" { break } }"#,
            r#"workflow w { if not is_file "p" { break } }"#,
            r#"workflow w { in_parallel { run_cmd "x" } }"#,
            r#"workflow w { break }"#,
            r#"sandbox s { network none }"#,
            r#"service s { trigger interval { every 1h } init { break } run { break } cleanup { break } }"#,
            // value + block
            r#"workflow w { times 3 { break } }"#,
            r#"sandbox s { }
workflow w { in_sandbox s { break } }"#,
            r#"workflow w { in_worktree rev { break } }"#,
            r#"agent a { worker k { model opus } }"#,
            // two-block
            r#"workflow w { in_env { A "1" } { run_cmd "x" } }"#,
            // operand + prop-bag
            r#"workflow w { delete_dir "p" { force true } }"#,
            r#"workflow w { delete_file "p" { force true } }"#,
            r#"workflow w { run_cmd "x" { timeout 30s } }"#,
            r#"agent a { worker k { } }
workflow w { run_agent a { prompt "hi" } }"#,
        ];
        for c in constructs {
            assert_spacing_invariant(c);
        }
    }

    /// A7 (DECIDE): a `{` on the **next line** is accepted for every block that
    /// reaches its body through `expect_open_brace` (which skips separators first),
    /// parsing identically to the same-line form. The block-less command/override
    /// forms instead require a same-line `{`, so a next-line brace ends the
    /// block-less form (covered by `next_line_brace_ends_a_block_less_form`).
    #[test]
    fn a7_brace_on_the_next_line_is_accepted_for_block_constructs() {
        // A next-line brace parses the same shape as the same-line form (only the
        // body's source line shifts, so compare structure, not `Break` lines).
        match &steps("times 3\n{\nbreak\n}")[0] {
            Step::Repeat { times, body } => {
                assert_eq!(*times, 3);
                assert!(matches!(body[..], [Step::Break { .. }]));
            }
            other => panic!("expected a repeat, got {other:?}"),
        }
        match &steps("if is_file \"p\"\n{\nbreak\n}")[0] {
            Step::If { body, .. } => assert!(matches!(body[..], [Step::Break { .. }])),
            other => panic!("expected an if, got {other:?}"),
        }
        // A workflow header's brace may also drop to the next line.
        assert_eq!(
            load("workflow w\n{\nbreak\n}").unwrap().workflows[0]
                .steps
                .len(),
            1
        );
    }

    /// A block-less command's prop bag and a `run_agent` override must open on the
    /// **same line**: a newline before the `{` ends the block-less form, so the
    /// brace begins the next construct rather than attaching. `run_cmd "x"` then a
    /// braced block on the next line therefore parses as a bare `run_cmd` followed
    /// by a stray-brace fault (the `{` where a step keyword was expected).
    #[test]
    fn next_line_brace_ends_a_block_less_form() {
        // `run_cmd "x"` with the bag on the next line: the bare run_cmd takes no
        // bag, and the next-line `{` is an unknown-step lead (a non-word token).
        match load("workflow w {\nrun_cmd \"x\"\n{ timeout 30s }\n}").unwrap_err() {
            ConfigError::UnknownStep { word, .. } => assert_eq!(word, "{"),
            other => panic!("expected an unknown-step `{{`, got {other:?}"),
        }
    }

    /// A13: an `else` chains only when it directly follows the body's `}` (same
    /// line) — spacing around those braces does not matter, but a **newline**
    /// between `}` and `else` breaks the chain, leaving `else` a separate (unknown)
    /// step. Pins the observed same-line rule.
    #[test]
    fn a13_else_chains_only_on_the_same_line_as_the_closing_brace() {
        let with_else = steps(r#"if is_file "p" { break } else { fail }"#);
        for glued in [
            r#"if is_file "p" { break } else {break}"#,
            r#"if is_file "p" { break } else{ break }"#,
            r#"if is_file "p" { break }else{break}"#,
        ] {
            // The else branch is present (non-empty) in every same-line form.
            match &steps(glued)[0] {
                Step::If { else_body, .. } => assert_eq!(else_body.len(), 1, "{glued:?}"),
                other => panic!("expected an if, got {other:?}"),
            }
        }
        // Sanity: the baseline has an else branch too.
        assert!(matches!(&with_else[0], Step::If { else_body, .. } if else_body.len() == 1));
        // A newline before `else` breaks the chain: `else` is read as a next step.
        match load("workflow w {\nif is_file \"p\" { break }\nelse { break }\n}").unwrap_err() {
            ConfigError::UnknownStep { word, .. } => assert_eq!(word, "else"),
            other => panic!("expected unknown-step `else`, got {other:?}"),
        }
    }

    /// A15 (DECIDE): a closing `}` terminates the entry, so a statement may follow
    /// it immediately on the same line — `{ break }run_cmd "x"` is two steps (the
    /// `}` is the separator, no `;`/newline needed).
    #[test]
    fn a15_closing_brace_lets_a_statement_follow_on_the_same_line() {
        let body = steps(r#"times 1 { break }run_cmd "x""#);
        assert_eq!(body.len(), 2);
        assert!(matches!(body[0], Step::Repeat { .. }));
        assert!(matches!(body[1], Step::RunCmd { .. }));
    }

    /// A14: a `not` prefix glued to its command keyword (`if not is_file …`)
    /// still parses — `not` is the unary operator, and gluing the surrounding
    /// braces does not change the negated guard. (The full spacing sweep runs in
    /// the construct table; here we pin the `Guard::Not`.)
    #[test]
    fn a14_not_prefixed_guard_negates() {
        match &steps(r#"if not is_file "p" { break }"#)[0] {
            Step::If { guard, .. } => assert!(matches!(guard, Guard::Not(_))),
            other => panic!("expected an if, got {other:?}"),
        }
    }

    // --- B. empty blocks -------------------------------------------------------

    /// B17/B21/B23–B30: an empty `{ }` body on every step/definition construct is
    /// accepted and yields an empty body (`Vec<Step>` / `SettingsTree`).
    #[test]
    fn empty_blocks_are_accepted_across_constructs() {
        // Step bodies: the workflow's single step carries an empty body.
        let empty_body = [
            (r#"if is_file "p" { }"#, "if"),
            (r#"times 3 { }"#, "times"),
            (r#"in_parallel { }"#, "in_parallel"),
            (r#"in_worktree r { }"#, "in_worktree"),
        ];
        for (body, label) in empty_body {
            let s = steps(body);
            assert_eq!(s.len(), 1, "{label}");
        }
        // in_env with an empty body (B27 is empty bindings, here empty body).
        assert!(matches!(
            &steps(r#"in_env { A "1" } { }"#)[0],
            Step::InEnv { body, .. } if body.is_empty()
        ));
        // in_env with empty bindings and a non-empty body (B27).
        assert!(matches!(
            &steps(r#"in_env { } { run_cmd "a" }"#)[0],
            Step::InEnv { bindings, body } if bindings.is_empty() && body.len() == 1
        ));
        // Definitions with empty bodies.
        let cfg = load("workflow w { }").unwrap();
        assert!(cfg.workflows[0].steps.is_empty());
        let cfg = load("agent a { }").unwrap();
        assert!(cfg.agents[0].settings.is_empty());
        let cfg = load("agent a { worker k { } }").unwrap();
        assert_eq!(cfg.agents[0].worker_kind, "k");
        assert!(cfg.agents[0].settings.is_empty());
        // Service lifecycle bodies, each empty.
        let cfg = load("service s { trigger interval { every 1h } init { } run { } cleanup { } }")
            .unwrap();
        assert!(cfg.services[0].init.is_empty());
        assert!(cfg.services[0].on_trigger.is_empty());
        assert!(cfg.services[0].cleanup.is_empty());
    }

    /// B18–B20: an `if`/`else` accepts empty branches in any combination — both
    /// empty, empty-else-only, empty-then-only.
    #[test]
    fn if_else_accepts_empty_branches_in_any_combination() {
        let cases = [
            (r#"if is_file "p" { } else { }"#, 0, 0),
            (r#"if is_file "p" { break } else { }"#, 1, 0),
            (r#"if is_file "p" { } else { break }"#, 0, 1),
        ];
        for (body, want_body, want_else) in cases {
            match &steps(body)[0] {
                Step::If {
                    body, else_body, ..
                } => {
                    assert_eq!(body.len(), want_body, "{body:?}");
                    assert_eq!(else_body.len(), want_else, "{body:?}");
                }
                other => panic!("expected an if, got {other:?}"),
            }
        }
    }

    /// B22 (DECIDE): `times 0 { … }` is valid and carries a count of zero (zero
    /// iterations), distinct from the bad-count default of 1.
    #[test]
    fn b22_times_zero_is_valid_zero_iterations() {
        match &steps(r#"times 0 { break }"#)[0] {
            Step::Repeat { times, .. } => assert_eq!(*times, 0),
            other => panic!("expected repeat, got {other:?}"),
        }
    }

    /// B31 (DECIDE): an empty `sandbox NAME { }` is valid with an empty policy tree.
    #[test]
    fn b31_empty_sandbox_is_valid_empty_policy() {
        let cfg = load("sandbox s { }").unwrap();
        assert_eq!(cfg.sandboxes[0].name, "s");
        assert!(cfg.sandboxes[0].policy.is_empty());
    }

    /// B32 (DECIDE): an empty `trigger KIND { }` parses to an empty settings tree at
    /// the grammar level (a provider may later require keys, but that is not a parse
    /// fault).
    #[test]
    fn b32_empty_trigger_settings_parse() {
        let cfg = load("service s { trigger interval { } }").unwrap();
        assert_eq!(cfg.services[0].trigger.kind, "interval");
        assert!(cfg.services[0].trigger.settings.is_empty());
    }

    /// v1's `none` trigger's brace-optional grammar: both the braced `trigger none
    /// { }` and the **braceless** `trigger none` parse to an empty settings tree, and
    /// the braceless form composes with the next service key on the same line with no
    /// separator (the load-bearing inline case — a naive optional-block change would fault
    /// this with `MissingSeparator`). v1's `none` loads as the registry's `manual` kind.
    #[test]
    fn v1_none_trigger_brace_optional_both_forms_parse() {
        // Inline braceless: `trigger none` immediately before `on_trigger`, no separator.
        let cfg = load(r#"service s { trigger none run { run_cmd "true" } }"#).unwrap();
        assert_eq!(cfg.services[0].trigger.kind, "manual");
        assert!(cfg.services[0].trigger.settings.is_empty());
        assert!(!cfg.services[0].on_trigger.is_empty());

        // Braced empty block, then a following key.
        let cfg = load(r#"service s { trigger none { } run { run_cmd "true" } }"#).unwrap();
        assert_eq!(cfg.services[0].trigger.kind, "manual");
        assert!(cfg.services[0].trigger.settings.is_empty());

        // Braceless, newline-separated (the ordinary multi-line form).
        let cfg = load("service s {\ntrigger none\nrun { run_cmd \"true\" }\n}").unwrap();
        assert_eq!(cfg.services[0].trigger.kind, "manual");

        // Braceless trigger as the last statement (followed only by the service `}`).
        let cfg = load("service s { run { break }\ntrigger none }").unwrap();
        assert_eq!(cfg.services[0].trigger.kind, "manual");
    }

    /// The braceless-trigger separator reset is scoped to the trigger statement only: a
    /// genuine missing separator between two *value-terminated* statements elsewhere in
    /// the service still faults `MissingSeparator` (the reset cannot mask it).
    #[test]
    fn braceless_trigger_reset_does_not_mask_a_later_missing_separator() {
        // `trigger none` then, on the next line, two value-terminated keys abutting
        // (`autostart false work_dir "x"`) with no separator between them.
        let err = load("service s {\ntrigger none\nautostart false work_dir \"x\"\n}").unwrap_err();
        assert!(
            matches!(err, ConfigError::MissingSeparator { .. }),
            "expected MissingSeparator, got {err:?}"
        );
    }

    /// B33: an empty prop bag `{ }` equals *no bag* on every command step that
    /// stores one — the stored props tree is empty either way, and `run_cmd`'s
    /// typed fields default.
    #[test]
    fn b33_empty_prop_bag_equals_no_bag_on_command_steps() {
        assert_eq!(steps(r#"delete_dir "p" { }"#), steps(r#"delete_dir "p""#));
        assert_eq!(steps(r#"delete_file "p" { }"#), steps(r#"delete_file "p""#));
        assert_eq!(steps(r#"create_dir "p" { }"#), steps(r#"create_dir "p""#));
        assert_eq!(steps(r#"run_cmd "x" { }"#), steps(r#"run_cmd "x""#));
        // is_file stores no props, so bag/no-bag are the same step.
        assert_eq!(steps(r#"is_file "p" { }"#), steps(r#"is_file "p""#));
    }

    /// B34/B35: a block containing only comments/blank lines, or only `;` (empty
    /// statements), parses to an empty body — separators and comments are skipped
    /// exactly like blank lines (C40).
    #[test]
    fn b34_b35_comment_only_and_semicolon_only_blocks_are_empty() {
        for body in ["times 1 {\n# just a comment\n\n}", "times 1 { ; ; ; }"] {
            match &steps(body)[0] {
                Step::Repeat { body, .. } => assert!(body.is_empty(), "{body:?}"),
                other => panic!("expected a repeat, got {other:?}"),
            }
        }
    }

    // --- C. semicolons / one-line statements -----------------------------------

    /// C36–C44: `;` is the inline newline. Every semicolon-packed form parses to
    /// the same step list as its newline-separated equivalent — including trailing/
    /// leading/`;;` (C40) runs, `;` adjacent to braces, and a whole body on one
    /// line.
    #[test]
    fn semicolons_are_equivalent_to_newlines() {
        let newline = steps("run_cmd \"a\"\nrun_cmd \"b\"");
        for packed in [
            r#"run_cmd "a"; run_cmd "b""#,
            r#"run_cmd "a" ; run_cmd "b""#,
            r#";run_cmd "a"; run_cmd "b";"#,
            r#"run_cmd "a";; run_cmd "b""#, // C40: `;;` is a skipped empty statement
        ] {
            assert_eq!(steps(packed), newline, "{packed:?}");
        }
        // C37: a block then a `;`-separated step.
        assert_eq!(
            steps(r#"if is_file "p" { break }; run_cmd "x""#),
            steps("if is_file \"p\" { break }\nrun_cmd \"x\""),
        );
        // C43: `;` immediately after `{` and before `}` inside a block is skipped.
        assert_eq!(steps("times 1 {; break ;}"), steps("times 1 { break }"));
    }

    // --- C(sep). the required statement separator (ADR-0007 §2.2) ---------------

    /// Two `Word`-led statements inside a block separated by only horizontal
    /// whitespace are a `MissingSeparator` fault, and the reported line is that of
    /// the *second* statement — the one that abutted the first — not the block
    /// header. A multi-line variant places the offending pair on line 3 to prove
    /// the diagnostic points at the abutting statement.
    #[test]
    fn missing_separator_reports_the_second_statements_line() {
        // Everything on line 1: the second `run_cmd` is line 1.
        match load(r#"workflow w { run_cmd "a" run_cmd "b" }"#).unwrap_err() {
            ConfigError::MissingSeparator { line } => assert_eq!(line, 1),
            other => panic!("expected MissingSeparator, got {other:?}"),
        }
        // The abutting pair sits on line 3 (header on 1, first stmt on 2).
        let src = "workflow w {\n  run_cmd \"a\"\n  run_cmd \"b\" run_cmd \"c\"\n}";
        match load(src).unwrap_err() {
            ConfigError::MissingSeparator { line } => assert_eq!(line, 3),
            other => panic!("expected MissingSeparator on line 3, got {other:?}"),
        }
    }

    #[test]
    fn missing_separator_rejects_the_reported_bool_prop_repro() {
        assert!(matches!(
            load(r#"workflow w { delete_dir ".afkd/selfdev" { recurse true force true } }"#)
                .unwrap_err(),
            ConfigError::MissingSeparator { .. }
        ));
    }

    /// An explicit `;` still separates two bool props, including leading,
    /// doubled, and trailing empty separators — each skipped, never a fault. Both
    /// forms load to the same two-prop `delete_dir` step.
    #[test]
    fn semicolons_separate_bool_props() {
        let plain = only_step(r#"workflow w { delete_dir "p" { recurse true; force true } }"#);
        let padded = only_step(r#"workflow w { delete_dir "p" {; recurse true;; force true; } }"#);
        assert_eq!(plain, padded);
        match plain {
            Step::DeleteDir { props, .. } => {
                assert!(props.bool("recurse").unwrap());
                assert!(props.bool("force").unwrap());
            }
            other => panic!("expected DeleteDir, got {other:?}"),
        }
    }

    /// A newline still separates two bool props (regression lock) — both
    /// `recurse` and `force` are carried. (Full-step equality with the `;` form
    /// would trip on the entries' source-line field, which differs by construction;
    /// the props themselves are what matters.)
    #[test]
    fn newline_separates_bool_props() {
        match only_step("workflow w { delete_dir \"p\" { recurse true\n force true } }") {
            Step::DeleteDir { props, .. } => {
                assert!(props.bool("recurse").unwrap());
                assert!(props.bool("force").unwrap());
            }
            other => panic!("expected DeleteDir, got {other:?}"),
        }
    }

    /// Two same-line steps with only whitespace are rejected, while the same
    /// pair joined by `;` or a newline both parse to the same two-`RunCmd` list.
    #[test]
    fn step_blocks_require_a_separator_between_steps() {
        assert!(matches!(
            load(r#"workflow w { run_cmd "a" run_cmd "b" }"#).unwrap_err(),
            ConfigError::MissingSeparator { .. }
        ));
        assert_eq!(
            steps(r#"run_cmd "a"; run_cmd "b""#),
            steps("run_cmd \"a\"\nrun_cmd \"b\""),
        );
    }

    /// A multi-atom list value is one statement, never split by the separator
    /// check — `tags a b c` parses to a single `List(["a","b","c"])` entry.
    ///
    /// A block-terminated settings entry followed by another key on the same line
    /// (`a { … } b { … }`) is **valid**, not a fault: the closing `}` is itself an
    /// entry terminator (ADR-0007 §2.2 / A15). This corrects the plan, which called
    /// this shape a violation — it contradicts the ADR's decided terminator set. In
    /// a settings block the value side is greedy, so two statements can never be
    /// packed on one line *without* a `}` between them; there is no reachable
    /// missing-separator manifestation here, and none is falsely raised.
    #[test]
    fn list_values_are_one_statement_and_block_terminated_entries_need_no_separator() {
        let cfg = load(r#"service s { trigger k { tags a b c } }"#).unwrap();
        let entries = cfg.services[0].trigger.settings.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "tags");
        assert_eq!(
            entries[0].value,
            Some(SettingsValue::List(vec![
                "a".into(),
                "b".into(),
                "c".into()
            ])),
        );

        // Two block-terminated entries packed on one line load fine — the `}` after
        // the first `{ x 1 }` terminates it, so `b` needs no `;`/newline.
        let two = load(r#"service s { trigger k { a { x 1 } b { y 2 } } }"#).unwrap();
        assert_eq!(two.services[0].trigger.settings.entries().len(), 2);
    }

    /// Every routed in-block loop whose statements end on a *value* rejects a
    /// same-line, separator-less pair with `MissingSeparator`, and the matching
    /// `;`-separated form loads Ok — a paired lock proving the shared helper covers
    /// each loop (interpretation Scope: all *reachable* in-block manifestations).
    ///
    /// The generic settings tree (`parse_settings_block_body`) is routed through the
    /// same helper but is deliberately absent here: its greedy list value plus the
    /// `}`-terminator rule (ADR-0007 §2.2) mean two statements can never be packed on
    /// one line without a `}` between them, so it has no reachable missing-separator
    /// case — see `list_values_are_one_statement_and_block_terminated_entries_need_no_separator`.
    #[test]
    fn all_in_block_loops_require_a_separator() {
        // (bad, good): the bad form packs two value-terminated statements with only
        // whitespace; the good form separates them with a `;` and must load.
        let cases = [
            (
                r#"workflow w { delete_dir "p" { recurse true force true } }"#,
                r#"workflow w { delete_dir "p" { recurse true; force true } }"#,
            ),
            // step body
            (
                r#"workflow w { run_cmd "a" run_cmd "b" }"#,
                r#"workflow w { run_cmd "a"; run_cmd "b" }"#,
            ),
            // env bindings
            (
                r#"workflow w { in_env { A "1" B "2" } { run_cmd "x" } }"#,
                r#"workflow w { in_env { A "1"; B "2" } { run_cmd "x" } }"#,
            ),
            // run_cmd typed prop bag
            (
                r#"workflow w { run_cmd "c" { timeout 1m timeout 2m } }"#,
                r#"workflow w { run_cmd "c" { timeout 1m; timeout 2m } }"#,
            ),
            // run_agent call-site override (the called agent is defined inline, since
            // the reference resolves at load)
            (
                r#"agent ag { worker k { } } workflow w { run_agent ag { prompt "p" timeout 1m } }"#,
                r#"agent ag { worker k { } } workflow w { run_agent ag { prompt "p"; timeout 1m } }"#,
            ),
            // service body
            (
                r#"service s { work_dir "/tmp" autostart true trigger interval { } }"#,
                r#"service s { work_dir "/tmp"; autostart true; trigger interval { } }"#,
            ),
            // agent body
            (
                r#"agent a { timeout 1h worker k { } }"#,
                r#"agent a { timeout 1h; worker k { } }"#,
            ),
        ];
        for (bad, good) in cases {
            assert!(
                matches!(load(bad), Err(ConfigError::MissingSeparator { .. })),
                "expected MissingSeparator for {bad:?}, got {:?}",
                load(bad),
            );
            assert!(
                load(good).is_ok(),
                "expected {good:?} to load, got {:?}",
                load(good)
            );
        }
    }

    // --- D. gluing / operand kinds ---------------------------------------------

    /// D45: `run_cmd"x"` (keyword glued to a string) parses to a `RunCmd` — the
    /// quote boundary splits keyword and operand, so it is identical to the spaced
    /// form.
    #[test]
    fn d45_keyword_glued_to_string_parses_as_the_command() {
        assert_eq!(steps(r#"run_cmd"x""#), steps(r#"run_cmd "x""#));
        assert_eq!(steps(r#"is_file"p""#), steps(r#"is_file "p""#));
    }

    /// D50/D51: a keyword glued to a **bare word** (`sleep10s`, `times3`) is a single
    /// word and so an unknown step — the gluing does not silently make it `sleep`/
    /// `times`.
    #[test]
    fn d50_d51_keyword_glued_to_a_bareword_is_an_unknown_step() {
        for (src, glued) in [("sleep10s", "sleep10s"), ("times3", "times3")] {
            match load(&format!("workflow w {{ {src} }}")).unwrap_err() {
                ConfigError::UnknownStep { word, .. } => assert_eq!(word, glued),
                other => panic!("expected unknown-step {glued:?}, got {other:?}"),
            }
        }
    }

    /// The `times` count is read bare or quoted through `read_opt_value`: `times "3"`
    /// now parses to the same `Repeat { times: 3 }` as bare `times 3`, block still
    /// attached. (Previously a quoted count was an `UnexpectedBrace`.)
    #[test]
    fn times_count_accepts_bare_or_quoted() {
        let bare = steps(r#"times 3 { break }"#);
        let quoted = steps(r#"times "3" { break }"#);
        assert_eq!(bare, quoted);
        match &bare[0] {
            Step::Repeat { times, body } => {
                assert_eq!(*times, 3);
                assert_eq!(body, &vec![Step::Break { line: 1 }]);
            }
            other => panic!("expected Repeat, got {other:?}"),
        }
    }

    /// D54 (DECIDE): an empty-string operand is allowed — `run_cmd ""` / `is_file
    /// ""` parse to a step with an empty command/path (a legal, if useless, value).
    #[test]
    fn d54_empty_string_operand_is_allowed() {
        assert_eq!(
            steps(r#"run_cmd """#),
            vec![Step::RunCmd {
                cmd: String::new(),
                timeout: None,
                detached: false
            }]
        );
        assert_eq!(
            steps(r#"is_file """#),
            vec![Step::IsFile {
                path: String::new()
            }]
        );
    }

    /// D52: a bare-word operand and a quoted operand are equivalent when the value
    /// has no special chars (`in_worktree rev` == `in_worktree "rev"`).
    #[test]
    fn d52_bareword_and_quoted_operands_are_equivalent() {
        assert_eq!(
            steps(r#"in_worktree rev { break }"#),
            steps(r#"in_worktree "rev" { break }"#),
        );
    }

    /// D53: an operand with spaces or unicode needs quotes, and then round-trips
    /// verbatim into the command/path.
    #[test]
    fn d53_quoted_operand_carries_spaces_and_unicode() {
        match &steps(r#"run_cmd "echo 日本 🚀""#)[0] {
            Step::RunCmd { cmd, .. } => assert_eq!(cmd, "echo 日本 🚀"),
            other => panic!("expected run_cmd, got {other:?}"),
        }
    }

    /// The `run_cmd` operand may be bare or quoted; both store the same command —
    /// `run_cmd true` == `run_cmd "true"` (complements `d54`/`d53`).
    #[test]
    fn run_cmd_operand_bare_equals_quoted() {
        let bare = steps(r#"run_cmd true"#);
        let quoted = steps(r#"run_cmd "true""#);
        assert_eq!(bare, quoted);
        assert_eq!(
            bare,
            vec![Step::RunCmd {
                cmd: "true".into(),
                timeout: None,
                detached: false,
            }]
        );
    }

    /// D55: `run_agent`/`run_workflow` need a name. A `run_agent` with no name (the
    /// block or EOF where the name belongs) is a fault, never a nameless call.
    #[test]
    fn d55_run_agent_without_a_name_faults() {
        assert!(load("workflow w { run_agent { prompt \"x\" } }").is_err());
        assert!(load("workflow w { run_agent\n}").is_err());
    }

    /// The `run_agent` call-site name may be bare or quoted; both parse to the same
    /// name and keep the override block — `run_agent planner { prompt "x" }` ==
    /// `run_agent "planner" { prompt "x" }`.
    #[test]
    fn run_agent_name_accepts_bare_or_quoted() {
        let bare = steps(r#"run_agent planner { prompt "x" }"#);
        let quoted = steps(r#"run_agent "planner" { prompt "x" }"#);
        assert_eq!(bare, quoted);
        match &bare[0] {
            Step::RunAgent { name, over } => {
                assert_eq!(name, "planner");
                assert_eq!(over.prompt, Prompt::Inline("x".into()));
            }
            other => panic!("expected run_agent, got {other:?}"),
        }
    }

    /// `run_workflow`'s name may be bare or quoted — `run_workflow w` ==
    /// `run_workflow "w"` — both storing the same name.
    #[test]
    fn run_workflow_name_bare_equals_quoted() {
        let bare = steps(r#"run_workflow w"#);
        let quoted = steps(r#"run_workflow "w""#);
        assert_eq!(bare, quoted);
        assert_eq!(bare, vec![Step::RunWorkflow { name: "w".into() }]);
    }

    // --- E. prompts ------------------------------------------------------------

    /// E60 (DECIDE): `prompt` and `prompt_file` write the same slot, so when both
    /// appear the **last one wins** (later replaces earlier), rather than erroring
    /// or combining.
    #[test]
    fn e60_prompt_and_prompt_file_are_last_wins() {
        // prompt then prompt_file ⇒ the file prompt wins.
        match &steps(r#"run_agent a { prompt "inline"; prompt_file "f" }"#)[0] {
            Step::RunAgent { over, .. } => assert_eq!(over.prompt, Prompt::File("f".into())),
            other => panic!("expected run_agent, got {other:?}"),
        }
        // prompt_file then prompt ⇒ the inline prompt wins.
        match &steps(r#"run_agent a { prompt_file "f"; prompt "inline" }"#)[0] {
            Step::RunAgent { over, .. } => {
                assert_eq!(over.prompt, Prompt::Inline("inline".into()))
            }
            other => panic!("expected run_agent, got {other:?}"),
        }
    }

    /// A `run_agent` override `prompt`/`prompt_file` value may be bare or quoted;
    /// both parse to the same `Prompt` — `prompt hi` == `prompt "hi"` (Inline) and
    /// `prompt_file f` == `prompt_file "f"` (File).
    #[test]
    fn run_agent_override_prompt_bare_equals_quoted() {
        let over = |src: &str| match &steps(src)[0] {
            Step::RunAgent { over, .. } => over.prompt.clone(),
            other => panic!("expected run_agent, got {other:?}"),
        };
        assert_eq!(
            over(r#"run_agent a { prompt hi }"#),
            over(r#"run_agent a { prompt "hi" }"#),
        );
        assert_eq!(
            over(r#"run_agent a { prompt hi }"#),
            Prompt::Inline("hi".into())
        );
        assert_eq!(
            over(r#"run_agent a { prompt_file f }"#),
            over(r#"run_agent a { prompt_file "f" }"#),
        );
        assert_eq!(
            over(r#"run_agent a { prompt_file f }"#),
            Prompt::File("f".into())
        );
    }

    /// A `run_agent` override `timeout` value may be bare or quoted; both parse to
    /// the same `Some(Duration)` — `timeout 5m` == `timeout "5m"`.
    #[test]
    fn run_agent_override_timeout_accepts_bare_or_quoted() {
        let timeout = |src: &str| match &steps(src)[0] {
            Step::RunAgent { over, .. } => over.timeout,
            other => panic!("expected run_agent, got {other:?}"),
        };
        assert_eq!(
            timeout(r#"run_agent a { timeout 5m }"#),
            timeout(r#"run_agent a { timeout "5m" }"#),
        );
        assert_eq!(
            timeout(r#"run_agent a { timeout 5m }"#),
            Some(Duration::from_secs(300))
        );
    }

    // --- G. prop-bags ----------------------------------------------------------

    /// G74 (DECIDE): every `parse_bool` spelling — `yes`/`no`, `true`/`false`,
    /// `1`/`0`, `on`/`off` — is accepted for a command bool prop and reads to the
    /// right value through the stored tree.
    #[test]
    fn g74_bool_prop_accepts_every_spelling() {
        for (tok, want) in [
            ("yes", true),
            ("true", true),
            ("1", true),
            ("on", true),
            ("no", false),
            ("false", false),
            ("0", false),
            ("off", false),
        ] {
            match &steps(&format!(r#"delete_dir "p" {{ force {tok} }}"#))[0] {
                Step::DeleteDir { props, .. } => {
                    assert_eq!(props.bool("force").unwrap(), want, "force {tok}")
                }
                other => panic!("expected delete_dir, got {other:?}"),
            }
        }
    }

    /// The filesystem-verb bool props (`force`/`recurse`/`create_parents`) accept a
    /// bare or quoted value; both read to the same bool through the stored tree.
    #[test]
    fn fs_verb_bool_props_accept_bare_or_quoted() {
        // Read a bag bool off whichever fs-verb step the source produced.
        fn bag_bool(step: &Step, key: &str) -> bool {
            match step {
                Step::DeleteDir { props, .. } | Step::CreateDir { props, .. } => {
                    props.bool(key).unwrap()
                }
                other => panic!("expected a filesystem verb, got {other:?}"),
            }
        }
        for (bare_src, quoted_src, key) in [
            (
                r#"delete_dir "p" { force yes }"#,
                r#"delete_dir "p" { force "yes" }"#,
                "force",
            ),
            (
                r#"delete_dir "p" { recurse yes }"#,
                r#"delete_dir "p" { recurse "yes" }"#,
                "recurse",
            ),
            (
                r#"create_dir "d" { create_parents yes }"#,
                r#"create_dir "d" { create_parents "yes" }"#,
                "create_parents",
            ),
        ] {
            let bare = bag_bool(&steps(bare_src)[0], key);
            let quoted = bag_bool(&steps(quoted_src)[0], key);
            assert!(bare, "bare {key}");
            assert_eq!(quoted, bare, "quoted {key} must equal bare");
        }
    }

    /// G75/G78: an unknown bag key is recorded and rejected as an `UnknownProperty`;
    /// a `run_cmd` timeout with a bad duration is an `InvalidStepProp`.
    #[test]
    fn g75_g78_unknown_and_bad_bag_values_fault() {
        match load(r#"workflow w { delete_dir "p" { frobnicate true } }"#).unwrap_err() {
            ConfigError::UnknownProperty { key, context, .. } => {
                assert_eq!(key, "frobnicate");
                assert_eq!(context, "delete_dir");
            }
            other => panic!("expected UnknownProperty, got {other:?}"),
        }
        match load(r#"workflow w { run_cmd "x" { timeout 30x } }"#).unwrap_err() {
            ConfigError::InvalidStepProp { prop, value, .. } => {
                assert_eq!(prop, "timeout");
                assert_eq!(value, "30x");
            }
            other => panic!("expected InvalidStepProp, got {other:?}"),
        }
    }

    /// G76 (DECIDE): a duplicate declared bool prop is **recorded, not rejected**,
    /// and the engine read is **find-first** (the first occurrence wins). Contrast
    /// the typed `run_cmd` fields, which are **last-wins**.
    #[test]
    fn g76_duplicate_prop_resolution_is_pinned() {
        // Tree-backed bool prop (delete_dir force): both entries stored, first wins.
        match &steps(r#"delete_dir "p" { force true; force false }"#)[0] {
            Step::DeleteDir { props, .. } => {
                assert_eq!(props.len(), 2, "both duplicate entries are recorded");
                assert!(props.bool("force").unwrap(), "find-first: the first wins");
            }
            other => panic!("expected delete_dir, got {other:?}"),
        }
        // Typed run_cmd field (detached): last-wins.
        match &steps(r#"run_cmd "x" { detached false; detached true }"#)[0] {
            Step::RunCmd { detached, .. } => assert!(*detached, "last-wins on the typed field"),
            other => panic!("expected run_cmd, got {other:?}"),
        }
    }

    /// G80/G81: an empty bag equals no bag (see B33); a bag whose `{` is on the next
    /// line is not a bag — it becomes the following statement's block, so the
    /// command takes no bag. For `delete_dir`, the next-line `{ force true }` is
    /// then a stray-brace step lead.
    #[test]
    fn g81_bag_brace_on_next_line_does_not_attach() {
        match load("workflow w {\ndelete_dir \"p\"\n{ force true }\n}").unwrap_err() {
            ConfigError::UnknownStep { word, .. } => assert_eq!(word, "{"),
            other => panic!("expected unknown-step `{{`, got {other:?}"),
        }
    }

    // --- H. durations & numbers ------------------------------------------------

    /// H82/H84/H85: well-formed durations parse on `sleep`; `0s` is a zero wait; a
    /// malformed/compound/whitespace-split duration on `sleep` **degrades to zero**
    /// (the lenient leaf-step default), while the same bad value on a `run_cmd`
    /// timeout is a hard error.
    #[test]
    fn h_durations_on_sleep_and_timeout() {
        for (src, secs) in [
            ("sleep 10s", 10),
            ("sleep 30m", 1800),
            ("sleep 1h", 3600),
            ("sleep 0s", 0),
        ] {
            match &steps(src)[0] {
                Step::Sleep { dur } => assert_eq!(dur.as_secs(), secs, "{src}"),
                other => panic!("expected sleep, got {other:?}"),
            }
        }
        // H85: `500ms` is sub-second, not read as `m` (minutes).
        match &steps("sleep 500ms")[0] {
            Step::Sleep { dur } => assert_eq!(*dur, Duration::from_millis(500)),
            other => panic!("expected sleep, got {other:?}"),
        }
        // H83/H87: a compound/whitespace-split duration is not a duration; `sleep`
        // degrades it to ZERO rather than erroring.
        for bad in ["sleep 2h30m", "sleep 10", "sleep nonsense"] {
            match &steps(bad)[0] {
                Step::Sleep { dur } => assert_eq!(*dur, Duration::ZERO, "{bad}"),
                other => panic!("expected sleep, got {other:?}"),
            }
        }
        // The same bad value on a run_cmd timeout is a hard InvalidStepProp.
        assert!(matches!(
            load(r#"workflow w { run_cmd "x" { timeout 2h30m } }"#).unwrap_err(),
            ConfigError::InvalidStepProp { .. }
        ));
    }

    /// H86: `times` counts — a huge count parses, zero is zero (B22), a non-integer
    /// or quoted count is not a bare `u32` so it falls to the default 1 (non-integer)
    /// or faults (quoted, D51).
    #[test]
    fn h86_times_counts() {
        match &steps("times 1000000 { break }")[0] {
            Step::Repeat { times, .. } => assert_eq!(*times, 1_000_000),
            other => panic!("expected repeat, got {other:?}"),
        }
        // A non-integer count word is not a `u32` ⇒ the lenient default 1.
        match &steps("times abc { break }")[0] {
            Step::Repeat { times, .. } => assert_eq!(*times, 1),
            other => panic!("expected repeat, got {other:?}"),
        }
    }

    // --- I. lists --------------------------------------------------------------

    /// I88/I92/I93: a space-separated settings list carries every atom; quoted items
    /// keep their internal spaces; a long list round-trips. Read through a sandbox
    /// policy tree (a generic settings block).
    #[test]
    fn i_space_separated_lists_carry_every_atom() {
        let cfg = load(r#"sandbox s { read_only "/a" "/b c" "/d" }"#).unwrap();
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_only"),
            vec!["/a".to_string(), "/b c".to_string(), "/d".to_string()],
        );
        // I89: a single value reads as a one-element list.
        let cfg = load(r#"sandbox s { read_only "/only" }"#).unwrap();
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_only"),
            vec!["/only".to_string()]
        );
    }

    /// I90: a `,` between list items is a `StrayComma` — lists are space-separated
    /// (ADR-0007 §2.1), the comma kept only to raise this migration error.
    #[test]
    fn i90_comma_in_a_list_is_a_stray_comma() {
        assert!(matches!(
            load(r#"sandbox s { read_only "/a", "/b" }"#).unwrap_err(),
            ConfigError::StrayComma { .. }
        ));
    }

    /// I91: a list wraps across a `\` line-continuation — the continuation suppresses
    /// the terminating newline, so the atoms on both physical lines form one list.
    #[test]
    fn i91_list_spans_a_line_continuation() {
        let cfg = load("sandbox s {\nread_only \"/a\" \\\n\"/b\"\n}").unwrap();
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_only"),
            vec!["/a".to_string(), "/b".to_string()],
        );
    }

    // --- J. triggers / service / agent / sandbox -------------------------------

    /// J94/J95: every trigger kind's settings parse as a generic tree, and a vendor
    /// kind (`kanban`/`anything`) with arbitrary keys parses vendor-blind (no key is
    /// recognized or rejected at the config layer).
    #[test]
    fn j94_j95_trigger_settings_parse_vendor_blind() {
        for kind in ["interval", "daily", "hourly", "fswatch"] {
            let cfg = load(&format!("service s {{ trigger {kind} {{ every 1h }} }}")).unwrap();
            assert_eq!(cfg.services[0].trigger.kind, kind);
        }
        // A vendor kind with vendor keys: parsed, not interpreted. Entries are
        // newline/`;`-separated so each key takes its own scalar (all atoms on one
        // line would be a single space-separated list).
        let cfg =
            load("service s { trigger kanban {\nboard \"https://x\"\nlist \"Todo\"\n} }").unwrap();
        assert_eq!(cfg.services[0].trigger.kind, "kanban");
        assert_eq!(
            cfg.services[0].trigger.settings.opt_scalar("board"),
            Some("https://x")
        );
    }

    /// J96/J97/J98: an unknown service key is rejected with a suggestion; a duplicate
    /// single-instance `trigger` is a `DuplicateBlock`; a service with no trigger is
    /// a `ServiceWithoutTrigger`.
    #[test]
    fn j96_j97_j98_service_faults() {
        match load("service s { trigger interval { every 1h }\nsteps { break } }").unwrap_err() {
            ConfigError::UnknownProperty { key, context, .. } => {
                assert_eq!(key, "steps");
                assert_eq!(context, "service");
            }
            other => panic!("expected UnknownProperty, got {other:?}"),
        }
        assert!(matches!(
            load("service s { trigger interval { every 1h } trigger daily { at \"9\" } }")
                .unwrap_err(),
            ConfigError::DuplicateBlock { .. }
        ));
        assert!(matches!(
            load("service s { run { break } }").unwrap_err(),
            ConfigError::ServiceWithoutTrigger { .. }
        ));
    }

    /// The service-level `sandbox NAME` property (ADR-0015 §2, strict sugar over an
    /// outermost `in_sandbox`) parses to `Some(name)`, defaults to `None` when absent,
    /// is rejected as a duplicate like other single-value service keys, and rejects a
    /// missing value as a malformed scalar prop (mirrors `autostart`, J99). A quoted
    /// value parses the same as the bare form (see
    /// `service_sandbox_accepts_bare_or_quoted_name`).
    #[test]
    fn service_sandbox_property() {
        let cfg = load(
            "sandbox locked { network none }\n\
             service s { trigger interval { } sandbox locked }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].sandbox.as_deref(), Some("locked"));

        // Absent ⇒ None (byte-for-byte today's service).
        let cfg = load("service s { trigger interval { } }").unwrap();
        assert_eq!(cfg.services[0].sandbox, None);

        // A second `sandbox` line is a duplicate service key (like a repeated trigger);
        // both names are defined so the duplicate — not an unknown-ref — is the fault.
        assert!(matches!(
            load(
                "sandbox a { network none }\n\
                 sandbox b { network host }\n\
                 service s { trigger interval { } sandbox a; sandbox b }"
            )
            .unwrap_err(),
            ConfigError::DuplicateBlock { .. }
        ));

        // A missing value is a malformed scalar prop.
        assert!(matches!(
            load("service s { trigger interval { } sandbox }").unwrap_err(),
            ConfigError::InvalidServiceProp { .. }
        ));

        // A quoted value parses the same as the bare form (no longer rejected).
        let cfg = load(
            "sandbox locked { network none }\n\
             service s { trigger interval { } sandbox \"locked\" }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].sandbox.as_deref(), Some("locked"));
    }

    /// The service-level `sandbox NAME` value may be bare or quoted; both store the
    /// identical name — `sandbox repo-only` == `sandbox "repo-only"`.
    #[test]
    fn service_sandbox_accepts_bare_or_quoted_name() {
        let bare = load(
            "sandbox repo-only { network none }\n\
             service s { trigger interval { } sandbox repo-only }",
        )
        .unwrap();
        let quoted = load(
            "sandbox repo-only { network none }\n\
             service s { trigger interval { } sandbox \"repo-only\" }",
        )
        .unwrap();
        assert_eq!(bare.services[0].sandbox.as_deref(), Some("repo-only"));
        assert_eq!(quoted.services[0].sandbox, bare.services[0].sandbox);
    }

    /// The service-level `icon STRING` property mirrors `sandbox`'s scalar idiom — a known
    /// key that lowers a bare or quoted value, `None` when absent (then defaulted to 🔹 by
    /// `validate`), a missing value is a malformed scalar prop, and a second `icon` line is
    /// a `DuplicateBlock`. The value is any string, not just an emoji.
    #[test]
    fn service_icon_property() {
        // A bare emoji lexes as a single word and lowers verbatim.
        let cfg = load("service s { trigger interval { } icon 🧩 }").unwrap();
        assert_eq!(cfg.services[0].icon, "🧩");

        // A quoted non-emoji value is equivalent — any string is legal.
        let cfg = load("service s { trigger interval { } icon \"!\" }").unwrap();
        assert_eq!(cfg.services[0].icon, "!");

        // A multi-char icon is legal (6 cells, within the cap).
        let cfg = load("service s { trigger interval { } icon \"🧩🧩🧩\" }").unwrap();
        assert_eq!(cfg.services[0].icon, "🧩🧩🧩");

        // Absent ⇒ the default 🔹.
        let cfg = load("service s { trigger interval { } }").unwrap();
        assert_eq!(cfg.services[0].icon, "🔹");

        // A second `icon` line is a duplicate service key (like a repeated `group`).
        assert!(matches!(
            load("service s { trigger interval { } icon a; icon b }").unwrap_err(),
            ConfigError::DuplicateBlock { .. }
        ));

        // A missing value is a malformed scalar prop.
        assert!(matches!(
            load("service s { trigger interval { } icon }").unwrap_err(),
            ConfigError::InvalidServiceProp { .. }
        ));
    }

    /// `validate` rejects the layout-hostile icon shapes with an `InvalidIcon` carrying the
    /// specific [`IconFault`] and the service's line — an empty/zero-width value, a control
    /// char, and one wider than the cap. The default 🔹 is always accepted.
    #[test]
    fn service_icon_rejects_broken_values() {
        use crate::error::IconFault;

        // An empty icon measures zero cells.
        assert!(matches!(
            load("service s { trigger interval { } icon \"\" }").unwrap_err(),
            ConfigError::InvalidIcon {
                fault: IconFault::ZeroWidth,
                line: 1,
                ..
            }
        ));

        // A control char (a tab, escaped in the quoted value) is rejected.
        assert!(matches!(
            load("service s { trigger interval { } icon \"\\t\" }").unwrap_err(),
            ConfigError::InvalidIcon {
                fault: IconFault::ControlChar,
                ..
            }
        ));

        // A sprawling icon (12 cells, over the cap of 8) is rejected before it can clip the
        // name out of the Service column.
        assert!(matches!(
            load("service s { trigger interval { } icon \"🧩🧩🧩🧩🧩🧩\" }").unwrap_err(),
            ConfigError::InvalidIcon {
                fault: IconFault::TooWide,
                ..
            }
        ));
    }

    /// The service-level `description STRING` property takes the `icon` scalar idiom — a
    /// bare or quoted value lowers verbatim, absent lowers to the empty string (no `About`
    /// band), a missing value is a malformed scalar prop, and a second `description` line
    /// is a `DuplicateBlock`. An **unquoted** multi-word description is deliberately not
    /// special-cased: `read_opt_value` binds its first word and the rest fall to the
    /// shared unknown-service-property fault, exactly as they would after any scalar key.
    #[test]
    fn service_description_property() {
        // A bare single word lexes as one token and lowers verbatim.
        let cfg = load("service s { trigger interval { } description digest }").unwrap();
        assert_eq!(cfg.services[0].description, "digest");

        // A quoted sentence — the shape the docs teach — keeps its spaces and non-ASCII.
        let cfg = load(
            "service s { trigger interval { } description \"mails the 每日 listing summary ✓\" }",
        )
        .unwrap();
        assert_eq!(
            cfg.services[0].description,
            "mails the 每日 listing summary ✓"
        );

        // Absent ⇒ the empty string, which is the "no band, no row spent" key.
        let cfg = load("service s { trigger interval { } }").unwrap();
        assert_eq!(cfg.services[0].description, "");

        // A second `description` line is a duplicate service key naming both lines.
        match load("service s {\n  trigger interval { }\n  description a\n  description b\n}\n")
            .unwrap_err()
        {
            ConfigError::DuplicateBlock {
                keyword,
                first_line,
                second_line,
                ..
            } => {
                assert_eq!(keyword, "description");
                assert_eq!((first_line, second_line), (3, 4));
            }
            other => panic!("expected DuplicateBlock, got {other:?}"),
        }

        // A missing value is a malformed scalar prop.
        assert!(matches!(
            load("service s { trigger interval { } description }").unwrap_err(),
            ConfigError::InvalidServiceProp {
                prop: "description",
                ..
            }
        ));
    }

    /// An unquoted multi-word description binds its **first word** and strands the rest,
    /// which then fault exactly as they would after any other scalar key — the shared
    /// boundary, documented rather than special-cased. Asserted as *parity* with `icon`
    /// over the same stranded tail rather than against a hand-written expectation, so the
    /// two keys can never drift apart: a description with spaces must be quoted.
    #[test]
    fn an_unquoted_multi_word_description_faults_like_every_other_scalar_key() {
        let body = |key: &str| {
            format!("service s {{\n  trigger interval {{ }}\n  {key} mails the daily summary\n}}\n")
        };
        let described = load(&body("description")).unwrap_err();
        let iconed = load(&body("icon")).unwrap_err();
        assert_eq!(
            format!("{described}"),
            format!("{iconed}"),
            "an unquoted multi-word value faults the same after either scalar key"
        );
        assert_eq!(described.line(), Some(3), "located on the line as written");

        // Quoted, the same sentence is one token and lowers whole.
        let cfg =
            load("service s { trigger interval { } description \"mails the daily summary\" }")
                .unwrap();
        assert_eq!(cfg.services[0].description, "mails the daily summary");
    }

    /// `validate` rejects the band-hostile description shapes with an
    /// `InvalidDescription` carrying the specific [`DescriptionFault`], the value as
    /// written and the service's line — a control char (newline or tab), an
    /// empty/whitespace-only value, and one past the character cap. The cap counts
    /// **characters**, so a 200-char CJK sentence loads even though it paints 400 cells.
    ///
    /// [`DescriptionFault`]: crate::error::DescriptionFault
    #[test]
    fn a_layout_hostile_description_is_a_load_error() {
        use crate::error::DescriptionFault;
        use crate::validate::MAX_DESCRIPTION_LEN;

        // Value as written (post-unescape) ⇒ the fault it must draw.
        let cases: &[(&str, DescriptionFault)] = &[
            (
                "mails the digest\\nto the ops list",
                DescriptionFault::ControlChar,
            ),
            (
                "mails the digest\\tto the ops list",
                DescriptionFault::ControlChar,
            ),
            ("", DescriptionFault::Empty),
            ("   ", DescriptionFault::Empty),
        ];
        for (written, want) in cases {
            let src = format!(
                "service s {{\n  trigger interval {{ }}\n  description \"{written}\"\n}}\n"
            );
            match load(&src).unwrap_err() {
                ConfigError::InvalidDescription { value, fault, line } => {
                    assert_eq!(fault, *want, "for {written:?}");
                    // The value is echoed post-unescape, never trimmed.
                    assert_eq!(value, written.replace("\\n", "\n").replace("\\t", "\t"));
                    // Located at the service's block header, like the icon fault.
                    assert_eq!(line, 1, "for {written:?}");
                }
                other => panic!("expected InvalidDescription for {written:?}, got {other:?}"),
            }
        }

        // The cap is a character count, not a display width: 201 CJK characters (402
        // cells) is `TooLong`, and exactly 200 of them loads clean.
        let over = "媒".repeat(MAX_DESCRIPTION_LEN + 1);
        match load(&format!(
            "service s {{ trigger interval {{ }} description \"{over}\" }}"
        ))
        .unwrap_err()
        {
            ConfigError::InvalidDescription { value, fault, .. } => {
                assert_eq!(fault, DescriptionFault::TooLong);
                assert_eq!(value.chars().count(), MAX_DESCRIPTION_LEN + 1);
            }
            other => panic!("expected InvalidDescription, got {other:?}"),
        }
        let at_cap = "媒".repeat(MAX_DESCRIPTION_LEN);
        let cfg = load(&format!(
            "service s {{ trigger interval {{ }} description \"{at_cap}\" }}"
        ))
        .unwrap();
        assert_eq!(cfg.services[0].description, at_cap);
    }

    /// A namespaced service groups under its namespace; a bare (non-namespaced) service
    /// renders at the top level, in no bucket (`group == ""`). There is no explicit
    /// `group` key and no `.conf`-basename default — both were removed with the `group`
    /// key.
    #[test]
    fn a_services_namespace_is_its_only_group() {
        // `service ops::backup` groups under `ops`.
        let cfg = load("service ops::backup { trigger interval { } }").unwrap();
        assert_eq!(cfg.services[0].group, "ops");

        // A bare, non-namespaced service renders at the top level — the empty bucket.
        let cfg = load("service backup { trigger interval { } }").unwrap();
        assert_eq!(cfg.services[0].group, "");

        // Two services in the same namespace share one bucket — the
        // value `build_rows` folds on.
        let cfg = load(
            "service ops::a { trigger interval { } }\n\
             service ops::b { trigger interval { } }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].group, "ops");
        assert_eq!(cfg.services[1].group, "ops");
    }

    /// J100: agent/worker settings tolerate `;`-separated entries on one line, the
    /// worker kind word, and mixed spacing (`worker k { model opus; effort high }`).
    #[test]
    fn j100_worker_settings_accept_semicolons() {
        let cfg = load("agent a { worker k { model opus; effort high } }").unwrap();
        assert_eq!(cfg.agents[0].worker_kind, "k");
        assert_eq!(cfg.agents[0].settings.opt_scalar("model"), Some("opus"));
        assert_eq!(cfg.agents[0].settings.opt_scalar("effort"), Some("high"));
    }

    /// J101/J102: a sandbox policy carries `read_only`/`read_write` path lists and a
    /// `network host|none` value as a generic tree (the config layer stores, never
    /// interprets, these policy keys).
    #[test]
    fn j101_j102_sandbox_policy_is_a_generic_tree() {
        // `;`-separated so `network` is a scalar, not the head of a space-list.
        let cfg =
            load(r#"sandbox s { network host; read_write "/w1" "/w2"; read_only "/r" }"#).unwrap();
        let policy = &cfg.sandboxes[0].policy;
        assert_eq!(policy.opt_scalar("network"), Some("host"));
        assert_eq!(
            policy.list("read_write"),
            vec!["/w1".to_string(), "/w2".to_string()]
        );
        assert_eq!(policy.list("read_only"), vec!["/r".to_string()]);
    }

    // --- M. nesting combos -----------------------------------------------------

    /// M115/M116/M117/M118: a deep nest parses identically fully-spaced and
    /// fully-glued, and an independently-glued `if/else` nest is unaffected by
    /// per-brace spacing.
    #[test]
    fn m_deep_nests_are_spacing_invariant() {
        assert_spacing_invariant(
            r#"sandbox s { }
workflow w { times 3 { if is_file "p" { in_sandbox s { run_cmd "x" } } } }"#,
        );
        assert_spacing_invariant(
            r#"workflow w { in_worktree r { times 3 { if run_cmd "c" { break } } } }"#,
        );
        assert_spacing_invariant(
            r#"workflow w { if not is_file "p" { run_cmd "a" } else { run_cmd "b" } }"#,
        );
    }

    /// M120: an `else`-if is expressed as a nested `if` inside an `else` branch —
    /// the else body holds a single `If` step.
    #[test]
    fn m120_else_if_via_a_nested_if() {
        match &steps(r#"if is_file "a" { break } else { if is_file "b" { break } else { fail } }"#)
            [0]
        {
            Step::If { else_body, .. } => {
                assert_eq!(else_body.len(), 1);
                assert!(matches!(else_body[0], Step::If { .. }));
            }
            other => panic!("expected an if, got {other:?}"),
        }
    }

    /// M119: nesting one past `MAX_NESTING_DEPTH` faults as `NestingTooDeep` reading
    /// the bound from the constant (not a hard-coded number), never a stack overflow.
    /// (The existing `deeply_nested_blocks_fault_cleanly_instead_of_overflowing`
    /// exercises the step-body path; this pins the constant is the reported limit.)
    #[test]
    fn m119_one_past_the_depth_limit_reports_the_constant() {
        let nest = super::MAX_NESTING_DEPTH + 1;
        let mut src = String::from("workflow w {\n");
        for _ in 0..nest {
            src.push_str("times 1 {\n");
        }
        src.push_str("break\n");
        for _ in 0..nest {
            src.push_str("}\n");
        }
        src.push('}');
        match load(&src).unwrap_err() {
            ConfigError::NestingTooDeep { limit, .. } => {
                assert_eq!(limit, super::MAX_NESTING_DEPTH)
            }
            other => panic!("expected NestingTooDeep, got {other:?}"),
        }
    }

    // --- N. error cases (every malformed input is a clean ConfigError) ---------

    /// N121–N130: the malformed-input table. The row label is the source itself.
    #[test]
    fn error_cases_map_to_specific_config_error_variants() {
        // Each row: a malformed source and the predicate naming the variant it must
        // produce.
        type ErrCheck = fn(&ConfigError) -> bool;
        let cases: &[(&str, ErrCheck)] = &[
            // N121: a guardless `if { break }` — the `{` is not a command keyword.
            (r#"workflow w { if { break } }"#, |e| {
                matches!(e, ConfigError::GuardNotCommand { .. })
            }),
            // N122: a stray `}` where a step was expected.
            (r#"workflow w { } }"#, |e| {
                matches!(e, ConfigError::UnexpectedBrace { .. })
            }),
            // N123: an unclosed block at EOF.
            (r#"workflow w { times 1 { break "#, |e| {
                matches!(e, ConfigError::UnclosedBlock { .. })
            }),
            // N124: `else` with no preceding `if` is an unknown step.
            (r#"workflow w { else { break } }"#, |e| {
                matches!(e, ConfigError::UnknownStep { .. })
            }),
            // N125: `not` with no guard — `not` is only positional after `if`, so a
            // bare `not` step is an unknown step.
            (r#"workflow w { not is_file "p" }"#, |e| {
                matches!(e, ConfigError::UnknownStep { .. })
            }),
            // N128: a garbage token where a step is expected (a bare string).
            ("workflow w { \"loose\" }", |e| {
                matches!(e, ConfigError::UnknownStep { .. })
            }),
            // N129: a mismatched extra `{` where a step keyword was expected.
            (r#"workflow w { { } }"#, |e| {
                matches!(e, ConfigError::UnknownStep { .. })
            }),
            // N130: a reserved category keyword used where a step is expected is an
            // unknown step (the top-level kinds are not step keywords).
            (r#"workflow w { workflow x { } }"#, |e| {
                matches!(e, ConfigError::UnknownStep { .. })
            }),
        ];
        for (src, want) in cases {
            let err = load(src).unwrap_err();
            assert!(
                want(&err),
                "source {src:?} produced the wrong variant: {err:?}"
            );
        }
    }

    /// N126 (DECIDE): a `break` outside any loop is **not** a fault — it parses to a
    /// `Step::Break`. (Loop scoping is a validate/runtime concern; only a `break`
    /// escaping an `in_parallel` is rejected, and elsewhere.)
    #[test]
    fn n126_break_outside_a_loop_parses() {
        assert!(matches!(steps("break")[0], Step::Break { .. }));
    }

    /// ADR-0049 §3 (renamed by ADR-0052 §2): `afkd_quit` is a nullary
    /// keyword step like `break` — it parses to `Step::AfkdQuit` on its
    /// own, and mid-body between two steps it needs no separator (it is value-less,
    /// so no missing-separator fault).
    #[test]
    fn afkd_quit_parses_as_a_nullary_step() {
        assert!(matches!(steps("afkd_quit")[0], Step::AfkdQuit { .. }));

        let body = steps("run_cmd \"echo hi\"\nafkd_quit\nbreak");
        assert!(
            matches!(
                body.as_slice(),
                [
                    Step::RunCmd { .. },
                    Step::AfkdQuit { .. },
                    Step::Break { .. }
                ]
            ),
            "afkd_quit parses cleanly between two steps: {body:?}"
        );
    }

    /// The keyword string is not compiler-checked: `ser_step` and the `parse_step`
    /// arm are independent literals. `AfkdQuit` is excluded from
    /// `arb_step` (its parser-filled `line` would not survive the `line: 0`
    /// round-trip), so the `wellformed_configs_roundtrip` proptest never pins them
    /// against each other — this test does.
    #[test]
    fn afkd_quit_round_trips_through_the_serializer() {
        let mut out = String::new();
        ser_step(&Step::AfkdQuit { line: 0 }, &mut out);
        assert_eq!(out, "afkd_quit");

        assert!(matches!(steps(&out)[0], Step::AfkdQuit { .. }));
    }

    /// ADR-0028: `afkd_reload` is a nullary keyword step like `afkd_quit` — it
    /// parses to `Step::AfkdReload` on its own, and mid-body between two steps it
    /// needs no separator (it is value-less, so no missing-separator fault).
    #[test]
    fn afkd_reload_parses_as_a_nullary_step() {
        assert!(matches!(steps("afkd_reload")[0], Step::AfkdReload { .. }));

        let body = steps("run_cmd \"echo hi\"\nafkd_reload\nbreak");
        assert!(
            matches!(
                body.as_slice(),
                [
                    Step::RunCmd { .. },
                    Step::AfkdReload { .. },
                    Step::Break { .. }
                ]
            ),
            "afkd_reload parses cleanly between two steps: {body:?}"
        );
    }

    /// Reload is process-global (no target), so `afkd_reload` takes no operand: a
    /// trailing word is parsed as its own step keyword and rejected (unknown step),
    /// so the whole config fails to load.
    #[test]
    fn afkd_reload_rejects_an_operand() {
        assert!(
            load("workflow w { afkd_reload web }").is_err(),
            "an operand after afkd_reload must fail to load"
        );
    }

    /// The keyword string is not compiler-checked: `ser_step` and the `parse_step`
    /// arm are independent literals. `AfkdReload` is excluded from `arb_step` (its
    /// parser-filled `line` would not survive the `line: 0` round-trip), so the
    /// `wellformed_configs_roundtrip` proptest never pins them against each other —
    /// this test does.
    #[test]
    fn afkd_reload_round_trips_through_the_serializer() {
        let mut out = String::new();
        ser_step(&Step::AfkdReload { line: 0 }, &mut out);
        assert_eq!(out, "afkd_reload");

        assert!(matches!(steps(&out)[0], Step::AfkdReload { .. }));
    }

    // --- `run_plugin` (ADR-0082, amending §3) ---------------------------------

    /// The **last** step of workflow `w` whose body is `body`, destructured as a
    /// `run_plugin`. The body opens on line 2, so a step's own line is never 1 and an
    /// assertion about it cannot be satisfied by a definition header or a zero.
    fn plugin_step(body: &str) -> (String, String, SettingsTree, usize) {
        let parsed = load(&format!("workflow w {{\n{body}\n}}"))
            .unwrap_or_else(|e| panic!("body {body:?} failed to load: {e:?}"))
            .workflows[0]
            .steps
            .clone();
        match parsed.into_iter().next_back() {
            Some(Step::RunPlugin {
                name,
                verb,
                props,
                line,
            }) => (name, verb, props, line),
            other => panic!("expected a run_plugin, got {other:?}"),
        }
    }

    /// The bag's entries as `(key, inline value, nested keys)`, flattened one level so
    /// an assertion reads without rebuilding a `SettingsTree` by hand.
    fn bag(tree: &SettingsTree) -> Vec<(String, Option<SettingsValue>, Vec<String>)> {
        tree.entries()
            .iter()
            .map(|e| {
                (
                    e.key.clone(),
                    e.value.clone(),
                    e.block
                        .as_ref()
                        .map(|b| b.entries().iter().map(|i| i.key.clone()).collect())
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    /// `run_plugin NAME VERB { … }` parses in a body, with the bag read by the
    /// generic settings parser and the step's own line stamped.
    ///
    /// The bag is deliberately adversarial rather than a `foo`/`bar` placeholder: a
    /// **wide-glyph** scoped plugin name and verb, a **multi-line** value, an empty
    /// string, a **repeated** key (the array form a `repeatable` declaration lowers),
    /// and a **nested block** — the `[[command.block]]` shape. Every one of those is a
    /// value the flat boolean-prop parser the other command verbs use could not hold,
    /// which is the whole reason this verb reads its bag with `parse_settings_block`.
    #[test]
    fn run_plugin_parses_a_full_prop_bag_in_a_body() {
        let (name, verb, props, line) = plugin_step(
            "run_cmd \"true\"\n\
             run_plugin @媒体/linear 記録 {\n\
             \x20 text \"\"\"line one\nline twö\"\"\"\n\
             \x20 label triaged\n\
             \x20 label 媒体\n\
             \x20 empty \"\"\n\
             \x20 flag\n\
             \x20 move_to \"Done\" { at top }\n\
             }",
        );
        assert_eq!(name, "@媒体/linear");
        assert_eq!(verb, "記録");
        // Line 3: the frame's `workflow w {` is 1 and the `run_cmd` is 2, so this
        // cannot pass by reading a definition header or a hard-coded zero.
        assert_eq!(line, 3);
        assert_eq!(
            bag(&props),
            vec![
                (
                    "text".to_string(),
                    Some(SettingsValue::Scalar("line one\nline twö".into())),
                    vec![],
                ),
                (
                    "label".to_string(),
                    Some(SettingsValue::Scalar("triaged".into())),
                    vec![],
                ),
                // The repeat is **kept**, not collapsed: the manifest decides whether
                // the key is `repeatable`, and the grammar stays vendor-blind.
                (
                    "label".to_string(),
                    Some(SettingsValue::Scalar("媒体".into())),
                    vec![],
                ),
                (
                    "empty".to_string(),
                    Some(SettingsValue::Scalar(String::new())),
                    vec![]
                ),
                // A bare flag: no value and no block.
                ("flag".to_string(), None, vec![]),
                // A value beside a block, the `[[command.block]]` shape.
                (
                    "move_to".to_string(),
                    Some(SettingsValue::Scalar("Done".into())),
                    vec!["at".to_string()],
                ),
            ]
        );
    }

    /// A bagless `run_plugin` in a body parses with an empty tree, and a following
    /// step's block is never mistaken for its bag (the same-line rule `read_value`
    /// gives every command operand).
    #[test]
    fn run_plugin_without_a_bag_carries_an_empty_tree() {
        let parsed = steps("run_plugin linear is_stale\ntimes 2 { break }");
        assert_eq!(
            parsed[0],
            Step::RunPlugin {
                name: "linear".into(),
                verb: "is_stale".into(),
                props: SettingsTree::default(),
                line: 1,
            }
        );
        assert!(matches!(parsed[1], Step::Repeat { times: 2, .. }));
    }

    /// A **solo** guard keeps its bag (the two-block lookahead), and
    /// a bagless solo guard reads its one block as the body.
    #[test]
    fn run_plugin_is_a_solo_guard_with_and_without_a_bag() {
        let Guard::Cmd(step) =
            only_guard(r#"if run_plugin linear has_label { name "blocked" } { break }"#)
        else {
            panic!("expected a command leaf");
        };
        let Step::RunPlugin {
            name, verb, props, ..
        } = *step
        else {
            panic!("expected a run_plugin leaf");
        };
        assert_eq!((name.as_str(), verb.as_str()), ("linear", "has_label"));
        assert_eq!(
            bag(&props),
            vec![(
                "name".to_string(),
                Some(SettingsValue::Scalar("blocked".into())),
                vec![]
            )]
        );

        assert_eq!(
            only_guard(r#"if run_plugin linear is_stale { break }"#),
            leaf(Step::RunPlugin {
                name: "linear".into(),
                verb: "is_stale".into(),
                props: SettingsTree::default(),
                line: 1,
            })
        );
    }

    ///
    /// Written multi-line on purpose, so the two lines differ and the assertion
    /// cannot pass vacuously.
    #[test]
    fn a_compound_run_plugin_bag_faults_at_the_bags_own_line() {
        // The bag's `{` must be same-line with its verb (`read_value` stops at a
        // newline), so the two lines are separated by continuing the guard across one:
        // the `if` opens on line 3 and the offending brace sits on line 4.
        let src = "workflow w {\n\
                   \x20 run_cmd \"true\"\n\
                   \x20 if is_file \"x\" && \\\n\
                   \x20    run_plugin linear has_label { name \"blocked\" } \\\n\
                   \x20    { break }\n\
                   }\n";
        match load(src).unwrap_err() {
            ConfigError::GuardBagInCompound { line } => assert_eq!(line, 4),
            other => panic!("expected GuardBagInCompound, got {other:?}"),
        }
    }

    /// A **bagless** `run_plugin` leaf is legal anywhere inside a
    /// compound guard, so the refusal above is about the bag and not about the verb.
    #[test]
    fn a_bagless_run_plugin_leaf_is_legal_inside_a_compound_guard() {
        assert_eq!(
            only_guard(r#"if not run_plugin linear is_stale && is_file "x" { break }"#),
            and(
                not(leaf(Step::RunPlugin {
                    name: "linear".into(),
                    verb: "is_stale".into(),
                    props: SettingsTree::default(),
                    line: 1,
                })),
                isf("x"),
            )
        );
    }

    /// The **grammar** resolves nothing. The same source parses to
    /// the same step here, where no plugin registry exists at all — which is what
    /// "the file parses byte-identically on a host where the plugin is absent" means.
    /// Installation is judged at load, by the wiring (`app::factories`).
    #[test]
    fn run_plugin_parses_with_no_registry_in_sight() {
        let (name, verb, props, _) =
            plugin_step(r#"run_plugin no-such-plugin no_such_verb { k "v" }"#);
        assert_eq!(
            (name.as_str(), verb.as_str()),
            ("no-such-plugin", "no_such_verb")
        );
        assert_eq!(props.len(), 1);
        // …and nothing about it is an `UnknownStep`: the keyword is afkd's own.
        assert!(load(r#"workflow w { run_plugn linear comment }"#)
            .unwrap_err()
            .to_string()
            .contains("run_plugn"));
    }

    /// The keyword string and the bag's spelling are not compiler-checked: `ser_step`
    /// and the `parse_command_like` arm are independent literals. `RunPlugin` is
    /// excluded from `arb_step` (its parser-filled `line` would not survive the
    /// `line: 0` round-trip, and a generated name would name no installed plugin), so
    /// `wellformed_configs_roundtrip` never pins them against each other — this does.
    #[test]
    fn run_plugin_round_trips_through_the_serializer() {
        let (_, _, props, _) = plugin_step("run_plugin linear comment { text \"hi\"; label 媒体 }");
        let step = Step::RunPlugin {
            name: "@媒体/linear".into(),
            verb: "記録".into(),
            props: props.clone(),
            line: 0,
        };
        let mut out = String::new();
        ser_step(&step, &mut out);
        assert_eq!(
            out,
            "run_plugin \"@媒体/linear\" \"記録\" {\ntext \"hi\"\nlabel \"媒体\"\n}"
        );

        // Compared through `bag`, which reads keys, values and nested keys but not
        // lines: the serializer writes one entry per line where the source wrote two on
        // one, and a `SettingsEntry`'s line is a span, not content.
        let (name, verb, reparsed, _) = plugin_step(&out);
        assert_eq!(name, "@媒体/linear");
        assert_eq!(verb, "記録");
        assert_eq!(bag(&reparsed), bag(&props));
    }

    // --- The lane-width step (ADR-0052 §11) -----------------------------------

    /// The steps of workflow `w` whose body is `body`, loaded beside the lanes an
    /// `afkd_queue` operand resolves against — the [`lifecycle_steps`] shape, for lanes
    /// rather than services. A unicode lane rides along so the operand reader is
    /// exercised on something wider than ASCII.
    fn queue_steps(body: &str) -> Vec<Step> {
        let src = format!(
            "queue build {{ parallelism 3 }}\nqueue 媒体-lane\nworkflow w {{\n{body}\n}}\n"
        );
        load(&src)
            .unwrap_or_else(|e| panic!("body {body:?} failed to load: {e:?}"))
            .workflows[0]
            .steps
            .clone()
    }

    /// The lane and the width both survive the parse, for a bare, a quoted, and a
    /// unicode operand — and a repeated `parallelism` in the bag is **last-wins**, the
    /// rule the lane declaration's own bag carries (DECIDE G76).
    #[test]
    fn afkd_queue_parses_its_lane_and_its_width() {
        let cases = [
            ("afkd_queue build { parallelism 1 }", "build", 1),
            // Quoted, and at the top of the accepted range.
            (r#"afkd_queue "build" { parallelism 32 }"#, "build", 32),
            ("afkd_queue 媒体-lane { parallelism 2 }", "媒体-lane", 2),
            // Last-wins, as a repeated key in the declaration's bag is.
            (
                "afkd_queue build { parallelism 2; parallelism 3 }",
                "build",
                3,
            ),
        ];
        for (body, want_queue, want_parallelism) in cases {
            match &queue_steps(body)[0] {
                Step::AfkdQueue {
                    queue,
                    parallelism,
                    line,
                } => {
                    assert_eq!(queue, want_queue, "lane of {body:?}");
                    assert_eq!(*parallelism, want_parallelism, "width of {body:?}");
                    // The keyword's own line — the `workflow w {` header is line 3 of
                    // `queue_steps`' source, so the body starts on line 4.
                    assert_eq!(*line, 4, "line of {body:?}");
                }
                other => panic!("expected an afkd_queue step for {body:?}, got {other:?}"),
            }
        }
    }

    /// The bag is **required** and **same-line**. A bagless step, an empty bag, and a
    /// bag whose `{` opens on the next line all fault as the absent-value
    /// `InvalidQueueParallelism` at the **keyword's** line; so does a bare `parallelism`
    /// with no number, at the key's line. A missing operand faults too.
    #[test]
    fn afkd_queue_requires_a_same_line_parallelism_bag() {
        // Each source's `afkd_queue` sits on line 2, so the fault line separates "cited
        // the keyword" from "cited the brace" — the next-line-brace case would report 3.
        let absent: &[(&str, &str)] = &[
            ("workflow w {\nafkd_queue build\n}\n", "no bag at all"),
            ("workflow w {\nafkd_queue build { }\n}\n", "an empty bag"),
            (
                "workflow w {\nafkd_queue build\n{ parallelism 2 }\n}\n",
                "a next-line brace",
            ),
        ];
        for (src, what) in absent {
            match load(src).unwrap_err() {
                ConfigError::InvalidQueueParallelism { name, value, line } => {
                    assert_eq!(name, "build", "{what}");
                    assert_eq!(value, "", "{what}");
                    assert_eq!(line, 2, "{what} must cite the keyword's own line");
                }
                other => panic!("{what}: expected InvalidQueueParallelism, got {other:?}"),
            }
        }
        // A `parallelism` with no number is the *key's* shape fault, the declaration
        // bag's own rule — same variant, but the value is what was written.
        match load("workflow w {\nafkd_queue build { parallelism nope }\n}\n").unwrap_err() {
            ConfigError::InvalidQueueParallelism { name, value, line } => {
                assert_eq!((name.as_str(), value.as_str(), line), ("build", "nope", 2));
            }
            other => panic!("expected InvalidQueueParallelism, got {other:?}"),
        }
        // No operand: the `{` is where a name must be.
        assert!(
            matches!(
                load("workflow w {\nafkd_queue { parallelism 2 }\n}\n").unwrap_err(),
                ConfigError::UnexpectedBrace { .. }
            ),
            "an afkd_queue with no lane operand must fault"
        );
        // An unknown key beside a good width takes the lenient record-then-reject path
        // the declaration's bag takes, so it surfaces at validate with a did-you-mean.
        let typo =
            "queue build\nworkflow w {\nafkd_queue build { parallelism 2; paralelism 3 }\n}\n";
        match load(typo).unwrap_err() {
            ConfigError::UnknownProperty {
                key, suggestion, ..
            } => {
                assert_eq!(key, "paralelism");
                assert_eq!(suggestion.as_deref(), Some("parallelism"));
            }
            other => panic!("expected UnknownProperty, got {other:?}"),
        }
        // A typo *instead of* the key is the absent-width fault, not the did-you-mean:
        // the bag named no `parallelism`, which is the more fundamental of the two, and
        // it is raised at parse before the recorded unknown key reaches validate.
        let only_typo = "queue build\nworkflow w {\nafkd_queue build { paralelism 3 }\n}\n";
        assert!(
            matches!(
                load(only_typo).unwrap_err(),
                ConfigError::InvalidQueueParallelism { value, line: 3, .. } if value.is_empty()
            ),
            "a bag with only a typo'd key names no width, so the width fault is what loads report"
        );
    }

    /// The keyword string and the bag's spelling are not compiler-checked: `ser_step`
    /// and the `parse_afkd_queue` production are independent literals. `AfkdQueue` is
    /// excluded from `arb_step` (its parser-filled `line` would not survive the
    /// `line: 0` round-trip, and a generated lane would name no declared queue), so the
    /// `wellformed_configs_roundtrip` proptest never pins them against each other.
    #[test]
    fn afkd_queue_round_trips_through_the_serializer() {
        let step = Step::AfkdQueue {
            queue: "媒体-lane".to_string(),
            parallelism: 4,
            line: 0,
        };
        let mut out = String::new();
        ser_step(&step, &mut out);
        assert_eq!(out, "afkd_queue 媒体-lane { parallelism 4 }");

        match &queue_steps(&out)[0] {
            Step::AfkdQueue {
                queue, parallelism, ..
            } => {
                assert_eq!(queue, "媒体-lane");
                assert_eq!(*parallelism, 4);
            }
            other => panic!("expected an afkd_queue step, got {other:?}"),
        }
    }

    // --- The per-service lifecycle verbs (ADR-0052 §3) ------------------------

    /// The steps of workflow `w` whose body is `body`, loaded beside a service
    /// `nightly` so a `Named` operand resolves.
    ///
    /// The plain `steps()` helper cannot be used: it goes through `load()`, hence
    /// through `validate`, whose `UnknownService` check would reject every named
    /// operand in a config that defines no services.
    fn lifecycle_steps(body: &str) -> Vec<Step> {
        let src = format!(
            "service nightly {{\n  trigger none\n  run {{ run_cmd \"true\" }}\n}}\n\
             workflow w {{\n{body}\n}}\n"
        );
        load(&src)
            .unwrap_or_else(|e| panic!("body {body:?} failed to load: {e:?}"))
            .workflows[0]
            .steps
            .clone()
    }

    /// The steps of `workflow w { <body> }` straight from the **grammar**, skipping
    /// `validate`. The parse of a shape `validate` rejects (a `timeout`, an
    /// `afkd_start self`) can only be asserted here.
    fn parse_body(body: &str) -> Vec<Step> {
        let src = format!("workflow w {{\n{body}\n}}\n");
        let parsed = super::parse(&crate::lexer::lex(&src))
            .unwrap_or_else(|e| panic!("body {body:?} failed to parse: {e:?}"));
        match parsed.items.into_iter().next() {
            Some(super::Item::Workflow(wf)) => wf.steps,
            _ => panic!("body {body:?} did not parse to a workflow"),
        }
    }

    /// The load fault a `workflow w { <body> }` raises, with the `nightly` service
    /// defined (so only the body's own faults surface).
    fn lifecycle_err(body: &str) -> ConfigError {
        let src = format!(
            "service nightly {{\n  trigger none\n  run {{ run_cmd \"true\" }}\n}}\n\
             workflow w {{\n{body}\n}}\n"
        );
        load(&src).expect_err("expected a load fault")
    }

    /// Each of the four verbs parses to its own `LifecycleAction` with a `Named`
    /// operand and an empty prop bag (ADR-0052 §3).
    #[test]
    fn each_lifecycle_verb_parses_with_a_named_operand() {
        for (keyword, action) in [
            ("afkd_start", LifecycleAction::Start),
            ("afkd_stop", LifecycleAction::Stop),
            ("afkd_restart", LifecycleAction::Restart),
            ("afkd_trigger", LifecycleAction::Trigger),
        ] {
            match &lifecycle_steps(&format!("{keyword} nightly"))[0] {
                Step::AfkdLifecycle {
                    action: got,
                    target,
                    wait,
                    timeout,
                    ..
                } => {
                    assert_eq!(*got, action, "{keyword}");
                    assert_eq!(
                        *target,
                        LifecycleTarget::Named("nightly".into()),
                        "{keyword}"
                    );
                    assert_eq!(*wait, None, "{keyword}");
                    assert_eq!(*timeout, None, "{keyword}");
                }
                other => panic!("{keyword}: expected a lifecycle step, got {other:?}"),
            }
        }
    }

    /// ADR-0052 §3: the operand is read through the shared value reader, so a bare
    /// and a quoted service name are equivalent.
    #[test]
    fn a_lifecycle_operand_reads_bare_or_quoted() {
        assert_eq!(
            lifecycle_steps("afkd_stop nightly"),
            lifecycle_steps("afkd_stop \"nightly\""),
        );
    }

    /// ADR-0052 §3: `self` is reserved **only** in this operand position — it lexes
    /// as an ordinary `Word`, needing no lexer change — and it is the *value* `self`
    /// that selects `SelfService`, so the bare and quoted spellings agree here too.
    #[test]
    fn self_is_a_reserved_operand_bare_or_quoted() {
        for body in ["afkd_stop self", "afkd_stop \"self\""] {
            match &lifecycle_steps(body)[0] {
                Step::AfkdLifecycle { target, .. } => {
                    assert_eq!(*target, LifecycleTarget::SelfService, "{body}");
                }
                other => panic!("{body}: expected a lifecycle step, got {other:?}"),
            }
        }
    }

    /// The optional same-line bag carries both props, typed by the shared readers.
    /// (`validate` rejects the `timeout` in this release — pinned separately.)
    #[test]
    fn a_lifecycle_prop_bag_parses_wait_and_timeout() {
        // Parsed straight from the grammar: `load` would reject the `timeout`.
        let steps = parse_body("afkd_stop self { wait false; timeout 30s }");
        match &steps[0] {
            Step::AfkdLifecycle { wait, timeout, .. } => {
                assert_eq!(*wait, Some(false));
                assert_eq!(*timeout, Some(Duration::from_secs(30)));
            }
            other => panic!("expected a lifecycle step, got {other:?}"),
        }
    }

    /// The bag opens only on the operand's own line (the `run_agent`/`run_cmd` rule),
    /// so a block-less verb never swallows the next step's block.
    #[test]
    fn a_blockless_lifecycle_step_does_not_eat_the_next_steps_block() {
        let body = lifecycle_steps("afkd_stop self\ntimes 2 { break }");
        assert!(
            matches!(
                body.as_slice(),
                [
                    Step::AfkdLifecycle {
                        target: LifecycleTarget::SelfService,
                        wait: None,
                        ..
                    },
                    Step::Repeat { times: 2, .. }
                ]
            ),
            "expected two steps, got {body:?}"
        );
    }

    /// ADR-0052 §2: after the rename, keyword `afkd_restart` **is** the per-service
    /// verb and requires an operand, so an un-migrated daemon-wide `afkd_restart`
    /// faults as a missing operand carrying the migration pointer. (The hint is named
    /// directly, not computed: it is far past `suggest::nearest`'s bound.)
    ///
    /// Replaces `afkd_restart_keyword_now_faults_as_an_unknown_step`, exactly as that
    /// test's doc comment foretold.
    #[test]
    fn bare_afkd_restart_faults_with_a_migration_hint() {
        match lifecycle_err("  afkd_restart") {
            ConfigError::MissingLifecycleOperand {
                step, suggestion, ..
            } => {
                assert_eq!(step, "afkd_restart");
                assert_eq!(suggestion.as_deref(), Some("afkd_quit"));
            }
            other => panic!("expected a missing-operand fault, got {other:?}"),
        }
    }

    /// Only `afkd_restart` carries the migration pointer; the other three verbs fault
    /// with no hint. A same-line `{` where the operand belongs is a missing operand
    /// too — the bag never stands in for the name.
    #[test]
    fn a_missing_operand_on_the_other_verbs_carries_no_hint() {
        for body in [
            "  afkd_stop",
            "  afkd_start",
            "  afkd_trigger",
            "  afkd_stop { wait false }",
        ] {
            match lifecycle_err(body) {
                ConfigError::MissingLifecycleOperand { suggestion, .. } => {
                    assert_eq!(suggestion, None, "{body}");
                }
                other => panic!("{body}: expected a missing-operand fault, got {other:?}"),
            }
        }
    }

    /// Both props are strict: an unparseable value is an `InvalidStepProp` naming the
    /// verb, the prop, and the expected kind — never a silent default.
    #[test]
    fn a_bad_lifecycle_prop_value_is_a_hard_fault() {
        for (body, prop, expected) in [
            ("  afkd_stop self { wait maybe }", "wait", "boolean"),
            ("  afkd_stop self { timeout 30x }", "timeout", "duration"),
            // A truly-absent value is rejected the same way a bad one is.
            ("  afkd_stop self { wait }", "wait", "boolean"),
        ] {
            match lifecycle_err(body) {
                ConfigError::InvalidStepProp {
                    step,
                    prop: got_prop,
                    expected: got_expected,
                    ..
                } => {
                    assert_eq!(step, "afkd_stop", "{body}");
                    assert_eq!(got_prop, prop, "{body}");
                    assert_eq!(got_expected, expected, "{body}");
                }
                other => panic!("{body}: expected an invalid-prop fault, got {other:?}"),
            }
        }
    }

    /// An undeclared bag key takes the lenient record-then-reject path, surfacing as
    /// an `UnknownProperty` with a did-you-mean hint at validate time.
    #[test]
    fn an_unknown_lifecycle_prop_is_recorded_with_a_hint() {
        match lifecycle_err("  afkd_stop self { waite false }") {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "waite");
                assert_eq!(context, "afkd_stop");
                assert_eq!(suggestion.as_deref(), Some("wait"));
            }
            other => panic!("expected an unknown-property fault, got {other:?}"),
        }
    }

    /// The keyword strings are not compiler-checked: `ser_step` and the `parse_step`
    /// arm are independent literals, and `AfkdLifecycle` is excluded from `arb_step`
    /// (its parser-filled `line`, and a generated `Named` operand naming no service),
    /// so `wellformed_configs_roundtrip` never pins them against each other — this
    /// does, over all four actions.
    #[test]
    fn afkd_lifecycle_round_trips_through_the_serializer() {
        for action in [
            LifecycleAction::Start,
            LifecycleAction::Stop,
            LifecycleAction::Restart,
            LifecycleAction::Trigger,
        ] {
            let step = Step::AfkdLifecycle {
                action,
                // `SelfService`: a `Named` operand would need the round-trip's config to
                // define that service. `afkd_start self` is a validate fault, so the
                // re-parse goes through the grammar directly.
                target: LifecycleTarget::SelfService,
                wait: None,
                timeout: None,
                line: 0,
            };
            let mut out = String::new();
            ser_step(&step, &mut out);
            assert_eq!(out, format!("{} self", action.keyword()));

            match &parse_body(&out)[0] {
                Step::AfkdLifecycle {
                    action: got,
                    target,
                    ..
                } => {
                    assert_eq!(*got, action);
                    assert_eq!(*target, LifecycleTarget::SelfService);
                }
                other => panic!("expected a lifecycle step, got {other:?}"),
            }
        }
    }

    /// N127: `fail` with and without a reason, and the D1 rule that a reason is a
    /// same-line quoted string **or a bare single word** — a glued `fail"x"` still
    /// splits (quote is a boundary), and a bareword operand is an accepted reason.
    #[test]
    fn n127_fail_reason_rules() {
        assert!(matches!(&steps("fail")[0], Step::Fail { reason: None, .. }));
        match &steps(r#"fail "boom""#)[0] {
            Step::Fail { reason, .. } => assert_eq!(reason.as_deref(), Some("boom")),
            other => panic!("expected fail, got {other:?}"),
        }
        // Glued: the quote boundary splits `fail` and the string.
        match &steps(r#"fail"boom""#)[0] {
            Step::Fail { reason, .. } => assert_eq!(reason.as_deref(), Some("boom")),
            other => panic!("expected fail, got {other:?}"),
        }
        // A bareword operand after `fail` is now an accepted reason.
        match &steps("fail boom")[0] {
            Step::Fail { reason, .. } => assert_eq!(reason.as_deref(), Some("boom")),
            other => panic!("expected fail, got {other:?}"),
        }
    }

    /// A bare operand is exactly one token — the extra words are not slurped.
    /// `read_value`/the `Word` arm each consume a single token, so a multi-word
    /// operand still requires quotes; the leftover tokens fault downstream.
    #[test]
    fn a_bare_operand_is_not_slurped_past_one_token() {
        // The `,` and trailing words after the reason are not folded into it.
        assert!(load(r#"workflow w { fail damnit, the build broke }"#).is_err());
        // `include a b`: `a` is the target, the stray `b` faults at top level.
        assert!(load("include a b\n").is_err());
    }

    // --- property tests --------------------------------------------------------
    //
    // SAFETY: every generated structure is bounded. Recursive step bodies use
    // `prop_recursive` with small depth/size; collections and strings are capped;
    // numeric magnitudes are kept far from overflow. Generators aim for edge-case
    // coverage, not stress volume — inputs stay tiny.

    /// A bare identifier (non-empty, no spaces): used where the grammar needs a
    /// single word token, e.g. a `run_agent` name.
    fn ident() -> impl Strategy<Value = String> {
        prop::string::string_regex("[a-z][a-z0-9_]{0,5}").expect("valid regex")
    }

    /// A quote-safe value: printable, no `"`, `\`, or newline, bounded length. Used
    /// for everything serialized inside double quotes, so it round-trips verbatim.
    fn safe_value() -> impl Strategy<Value = String> {
        prop::string::string_regex("[a-zA-Z0-9 ._/-]{0,32}").expect("valid regex")
    }

    /// The workflow names a generated `run_workflow` may reference, and the agent
    /// names a generated `run_agent` may reference — fixed pools rather than arbitrary
    /// text because a step reference now **resolves at load** (`validate::resolve_step_refs`):
    /// an undefined name is a hard fault, so a freely generated name would fail
    /// validation instead of round-tripping, exactly as an `in_sandbox` reference would.
    /// [`ser_config`] defines every pool name, so any generated body loads.
    ///
    /// The pools are deliberately not all bare idents: a name with a space and a
    /// non-ASCII one keep the serializer's quoting under the property, which is the
    /// coverage an arbitrary name string was buying in these two positions.
    const REF_WORKFLOWS: [&str; 3] = ["helper", "nightly deploy", "後処理"];
    const REF_AGENTS: [&str; 3] = ["coder", "code reviewer", "編集者"];

    /// A reference into one of the pools above.
    fn arb_ref(pool: &'static [&'static str]) -> impl Strategy<Value = String> {
        (0..pool.len()).prop_map(move |i| pool[i].to_string())
    }

    /// A `run_agent` prompt: empty, inline, or file — never the triple-quoted form,
    /// whose dedent transform would (intentionally) not round-trip verbatim.
    fn arb_prompt() -> impl Strategy<Value = Prompt> {
        prop_oneof![
            Just(Prompt::Empty),
            safe_value().prop_map(Prompt::Inline),
            safe_value().prop_map(Prompt::File),
        ]
    }

    /// An `if` guard: a `run_cmd` leaf, or a `not`/`&&`/`||` over sub-guards
    /// (depth ≤ 3, well under the guard's node budget). Generating the compound
    /// arms is what puts `ser_guard`'s full parenthesization under the round-trip
    /// property: precedence and parens must survive *any* tree, not just the
    /// hand-written cases (ADR-0053).
    fn arb_guard() -> impl Strategy<Value = Guard> {
        let leaf = safe_value().prop_map(|cmd| {
            Guard::Cmd(Box::new(Step::RunCmd {
                cmd,
                timeout: None,
                detached: false,
            }))
        });
        leaf.prop_recursive(3, 8, 2, |inner| {
            prop_oneof![
                inner.clone().prop_map(|g| Guard::Not(Box::new(g))),
                (inner.clone(), inner.clone())
                    .prop_map(|(a, b)| Guard::And(Box::new(a), Box::new(b))),
                (inner.clone(), inner).prop_map(|(a, b)| Guard::Or(Box::new(a), Box::new(b))),
            ]
        })
    }

    /// A single step, with recursive bodies bounded by `prop_recursive`
    /// (depth ≤ 4, size ≤ 32, ≤ 3 branches) — well under the parser's depth cap.
    ///
    /// `run_agent` here carries a **prompt-only** override (no retuning): the
    /// prompt rides the step and its source line never matters, so generated and
    /// reparsed steps are structurally identical for the round-trip below. The
    /// retuning `timeout`/`worker { … }` surface — whose entries carry source
    /// lines — is exercised by its own structural round-trip proptest.
    fn arb_step() -> impl Strategy<Value = Step> {
        let leaf = prop_oneof![
            // Generated without a prop bag (`timeout: None`): the no-bag form is
            // the one the round-trip proves unchanged. Serializing a `{ timeout Ns }`
            // bag would add nothing the dedicated timeout unit tests don't cover.
            safe_value().prop_map(|cmd| Step::RunCmd {
                cmd,
                timeout: None,
                detached: false
            }),
            arb_ref(&REF_WORKFLOWS).prop_map(|name| Step::RunWorkflow { name }),
            safe_value().prop_map(|path| Step::PathExists { path }),
            safe_value().prop_map(|path| Step::IsFile { path }),
            safe_value().prop_map(|path| Step::IsDir { path }),
            // The fallible filesystem verbs are generated **without** a prop bag
            // (empty `props`): the no-bag form is the one this round-trip proves
            // unchanged, exactly as `run_cmd` is generated with `timeout: None`.
            // Their bag parsing/validation has dedicated unit tests.
            safe_value().prop_map(|path| Step::DeleteFile {
                path,
                props: SettingsTree::default(),
            }),
            safe_value().prop_map(|path| Step::DeleteDir {
                path,
                props: SettingsTree::default(),
            }),
            safe_value().prop_map(|path| Step::CreateDir {
                path,
                props: SettingsTree::default(),
            }),
            // A `break` carries a source line the parser fills in; the round-trip
            // below normalizes it (see `normalize_break_lines`) so a generated
            // `line: 0` compares equal to the reparsed line.
            Just(Step::Break { line: 0 }),
            // A `sleep` carries a whole-second duration so it round-trips through
            // the `Ns` serializer below and the existing `parse_duration` reader.
            (1u64..3600).prop_map(|s| Step::Sleep {
                dur: Duration::from_secs(s),
            }),
            (arb_ref(&REF_AGENTS), arb_prompt()).prop_map(|(name, prompt)| Step::RunAgent {
                name,
                over: AgentOverride {
                    prompt,
                    ..Default::default()
                },
            }),
        ];
        leaf.prop_recursive(4, 32, 3, |inner| {
            let body = prop::collection::vec(inner, 0..4);
            prop_oneof![
                (any::<u32>(), body.clone()).prop_map(|(times, body)| Step::Repeat { times, body }),
                // The `if` guard is generated as a boolean expression over `run_cmd`
                // leaves (no timeout): the form the round-trip proves unchanged. The
                // other typed-command guards have dedicated unit tests.
                (arb_guard(), body.clone()).prop_map(|(guard, body)| Step::If {
                    guard,
                    body,
                    else_body: vec![],
                }),
                (safe_value(), body.clone()).prop_map(|(rev, body)| Step::InWorktree { rev, body }),
                // `in_sandbox NAME { body }` is excluded from this round-trip: it
                // takes a *named reference* that `validate` resolves against the
                // defined sandboxes (ADR-0015 §2), and these generated configs
                // define none, so a generated reference would fail validation (not
                // round-trip). Its parse + validation is covered by the dedicated
                // `in_sandbox_*` unit tests above.
                // `in_parallel { body }`: a value-less body-bearing step. A `break`
                // generated directly inside it would be a load-time error (§5), so
                // the round-trip strips bare breaks from a parallel body first (see
                // `strip_parallel_breaks`) to keep generated configs well-formed.
                body.clone().prop_map(|body| Step::InParallel { body }),
                // `in_env { K "v" } { body }` (ADR-0023): a single literal binding —
                // one binding sidesteps the intra-block duplicate-key fault a
                // multi-binding generator could mint.
                (ident(), safe_value(), body).prop_map(|(name, value, body)| {
                    Step::InEnv {
                        bindings: vec![EnvBinding {
                            name,
                            value,
                            line: 0,
                        }],
                        body,
                    }
                }),
            ]
        })
    }

    /// A bounded workflow body.
    fn arb_body() -> impl Strategy<Value = Vec<Step>> {
        prop::collection::vec(arb_step(), 0..4)
    }

    /// Escape a value for a double-quoted literal. `safe_value` never contains `"`
    /// or `\`, so this is identity in practice — kept honest regardless.
    fn esc(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }

    fn ser_steps(steps: &[Step], out: &mut String) {
        for step in steps {
            ser_step(step, out);
            out.push('\n');
        }
    }

    /// Render a guard expression, **fully parenthesizing** every non-leaf child.
    /// Parens leave no trace in the `Guard` tree, so full parenthesization is the
    /// one rendering that round-trips any tree regardless of precedence.
    fn ser_guard(guard: &Guard, out: &mut String) {
        // A `not` binds a compound operand only through parens; a leaf needs none,
        // but wrapping it uniformly is still correct and keeps the renderer simple.
        fn operand(guard: &Guard, out: &mut String) {
            match guard {
                Guard::Cmd(_) => ser_guard(guard, out),
                _ => {
                    out.push('(');
                    ser_guard(guard, out);
                    out.push(')');
                }
            }
        }
        match guard {
            Guard::Cmd(step) => ser_step(step, out),
            Guard::Not(inner) => {
                out.push_str("not ");
                operand(inner, out);
            }
            Guard::And(lhs, rhs) => {
                operand(lhs, out);
                out.push_str(" && ");
                operand(rhs, out);
            }
            Guard::Or(lhs, rhs) => {
                operand(lhs, out);
                out.push_str(" || ");
                operand(rhs, out);
            }
        }
    }

    /// Render a settings tree back into the `KEY value? block?` source shape
    /// ([`Parser::parse_settings_block`] reads). Used by the `run_plugin` arm, whose
    /// bag *is* the step — the filesystem verbs elide theirs.
    fn ser_settings(tree: &SettingsTree, out: &mut String) {
        for entry in tree.entries() {
            out.push_str(&entry.key);
            match &entry.value {
                None => {}
                Some(SettingsValue::Scalar(v)) => out.push_str(&format!(" \"{}\"", esc(v))),
                Some(SettingsValue::List(atoms)) => {
                    for atom in atoms {
                        out.push_str(&format!(" \"{}\"", esc(atom)));
                    }
                }
            }
            if let Some(block) = &entry.block {
                out.push_str(" {\n");
                ser_settings(block, out);
                out.push('}');
            }
            out.push('\n');
        }
    }

    fn ser_step(step: &Step, out: &mut String) {
        match step {
            Step::RunCmd { cmd, .. } => out.push_str(&format!("run_cmd \"{}\"", esc(cmd))),
            Step::RunWorkflow { name } => out.push_str(&format!("run_workflow \"{}\"", esc(name))),
            Step::PathExists { path } => out.push_str(&format!("path_exists \"{}\"", esc(path))),
            Step::IsFile { path } => out.push_str(&format!("is_file \"{}\"", esc(path))),
            Step::IsDir { path } => out.push_str(&format!("is_dir \"{}\"", esc(path))),
            // The verbs are generated with an empty `props`, so serialize the bare
            // operand form (no prop bag).
            Step::DeleteFile { path, .. } => {
                out.push_str(&format!("delete_file \"{}\"", esc(path)))
            }
            Step::DeleteDir { path, .. } => out.push_str(&format!("delete_dir \"{}\"", esc(path))),
            Step::CreateDir { path, .. } => out.push_str(&format!("create_dir \"{}\"", esc(path))),
            // Excluded from `arb_step` for the reason `AfkdQuit` is (the parser-filled
            // `line` would not survive the `line: 0` round-trip) *and* because a
            // generated name would resolve against no installed plugin. Pinned instead
            // by the dedicated `run_plugin_round_trips_through_the_serializer`. The bag
            // is written back in full — unlike the filesystem verbs' elided boolean
            // bags, it carries the call's arguments.
            Step::RunPlugin {
                name, verb, props, ..
            } => {
                out.push_str(&format!("run_plugin \"{}\" \"{}\"", esc(name), esc(verb)));
                if !props.is_empty() {
                    out.push_str(" {\n");
                    ser_settings(props, out);
                    out.push('}');
                }
            }
            Step::Break { .. } => out.push_str("break"),
            // Like `Step::Fail`, `afkd_quit` is excluded from `arb_step`
            // (its parser-filled `line` would not survive the `line: 0` round-trip),
            // so the proptest never reaches this arm; it is pinned instead by the
            // dedicated `afkd_quit_round_trips_through_the_serializer`.
            Step::AfkdQuit { .. } => out.push_str("afkd_quit"),
            // Like `Step::AfkdQuit`, `afkd_reload` is excluded from `arb_step` (the
            // parser-filled `line` would not survive the `line: 0` round-trip), so
            // the proptest never reaches this arm; it is pinned instead by the
            // dedicated `afkd_reload_round_trips_through_the_serializer`.
            Step::AfkdReload { .. } => out.push_str("afkd_reload"),
            // Excluded from `arb_step` for the two reasons `AfkdLifecycle` is: the
            // parser-filled `line` would not survive the `line: 0` round-trip, and a
            // generated lane would name no declared queue, tripping the `UnknownQueue`
            // check the round-trip's `load` runs. Pinned instead by the dedicated
            // `afkd_queue_round_trips_through_the_serializer`. The bag is written back
            // in full — unlike the elided prop bags above, it *is* the step.
            Step::AfkdQueue {
                queue, parallelism, ..
            } => out.push_str(&format!(
                "afkd_queue {queue} {{ parallelism {parallelism} }}"
            )),
            // Excluded from `arb_step` for two reasons: the parser-filled `line`
            // would not survive the `line: 0` round-trip, and a generated `Named`
            // operand would name no service, tripping the `UnknownService` check the
            // round-trip's `load` runs. Pinned instead by the dedicated
            // `afkd_lifecycle_round_trips_through_the_serializer`. The prop bag is
            // elided, as the filesystem verbs' bags are: the bare form is the one the
            // round-trip proves unchanged.
            Step::AfkdLifecycle { action, target, .. } => {
                let operand = match target {
                    LifecycleTarget::SelfService => "self",
                    LifecycleTarget::Named(name) => name,
                };
                out.push_str(&format!("{} {operand}", action.keyword()));
            }
            Step::Sleep { dur } => out.push_str(&format!("sleep {}s", dur.as_secs())),
            Step::RunAgent { name, over } => {
                // Quoted like every other operand: a pool name may carry a space.
                out.push_str(&format!("run_agent \"{}\" {{\n", esc(name)));
                match &over.prompt {
                    Prompt::Empty => {}
                    Prompt::Inline(t) => out.push_str(&format!("prompt \"{}\"\n", esc(t))),
                    Prompt::File(t) => out.push_str(&format!("prompt_file \"{}\"\n", esc(t))),
                }
                out.push('}');
            }
            Step::Repeat { times, body } => {
                out.push_str(&format!("times {times} {{\n"));
                ser_steps(body, out);
                out.push('}');
            }
            Step::If {
                guard,
                body,
                else_body,
            } => {
                // Serialize the guard expression, then the body block. `else_body` is
                // rendered faithfully (the generator leaves it empty, but the
                // serializer stays honest so it round-trips any `Step::If`).
                out.push_str("if ");
                ser_guard(guard, out);
                out.push_str(" {\n");
                ser_steps(body, out);
                out.push('}');
                if !else_body.is_empty() {
                    out.push_str(" else {\n");
                    ser_steps(else_body, out);
                    out.push('}');
                }
            }
            Step::InWorktree { rev, body } => {
                out.push_str(&format!("in_worktree \"{}\" {{\n", esc(rev)));
                ser_steps(body, out);
                out.push('}');
            }
            Step::InSandbox { name, body } => {
                out.push_str(&format!("in_sandbox {name} {{\n"));
                ser_steps(body, out);
                out.push('}');
            }
            Step::InParallel { body } => {
                out.push_str("in_parallel {\n");
                ser_steps(body, out);
                out.push('}');
            }
            Step::InEnv { bindings, body } => {
                out.push_str("in_env {\n");
                for b in bindings {
                    out.push_str(&format!("{} \"{}\"\n", b.name, esc(&b.value)));
                }
                out.push_str("} {\n");
                ser_steps(body, out);
                out.push('}');
            }
            // `fail` renders its parseable surface: bare, or `fail "<reason>"`. Like
            // `in_sandbox`, `arb_step` does **not** generate `Step::Fail` — its
            // splice-stamped `file`/`line` would not survive a `line: 0, file: None`
            // generate→serialize→load→compare cycle — so this arm is present for
            // exhaustiveness and correctness but unexercised by the round-trip; the
            // `fail` surface is covered by the dedicated parse/behaviour tests.
            Step::Fail { reason, .. } => match reason {
                Some(r) => out.push_str(&format!("fail \"{}\"", esc(r))),
                None => out.push_str("fail"),
            },
            // `arb_step` does **not** generate `Step::ForEach` (the loop pass expands
            // it away before a lowered config is reached, so it never survives a
            // generate→serialize→load→compare cycle); this arm is present for
            // exhaustiveness and renders the parseable `foreach k v… in NAME { … }`
            // surface. The step form is covered by the dedicated `loops` tests.
            Step::ForEach {
                vars, map, body, ..
            } => {
                out.push_str(&format!("foreach {} in {map} {{\n", vars.join(" ")));
                ser_steps(body, out);
                out.push('}');
            }
            // `arb_step` does not generate v2 code either: it has no v1 surface.
            Step::Code { .. } => unreachable!("v2 code has no v1 spelling"),
        }
    }

    /// Normalize generated steps so they round-trip through load:
    ///
    /// - **break lines → 0.** A generated `break` carries `line: 0`; the parser
    ///   fills in the real source line. Zeroing the parsed lines (and leaving the
    ///   generated ones at 0) makes the two structurally comparable.
    /// - **strip bare breaks under `in_parallel`.** A `break` lexically inside an
    ///   `in_parallel` body but not enclosed by a `times` *within* it is a
    ///   load-time error (ADR-0009 §5/§11), so it cannot appear in a *well-formed*
    ///   generated config. We drop exactly those breaks (mirroring the validator's
    ///   nearest-enclosing-loop scope: a `times` inside the parallel re-permits a
    ///   `break` within it), keeping the generator's other shapes intact.
    ///
    /// `in_parallel_since_loop` tracks whether we have crossed an `in_parallel`
    /// boundary since the nearest enclosing `times` (or the top) — exactly the
    /// validator's predicate.
    fn normalize_steps(steps: &[Step], in_parallel_since_loop: bool) -> Vec<Step> {
        steps
            .iter()
            .filter_map(|s| normalize_step(s, in_parallel_since_loop))
            .collect()
    }

    fn normalize_step(step: &Step, in_parallel_since_loop: bool) -> Option<Step> {
        match step {
            // A bare break that would escape a parallel boundary is dropped; any
            // other break normalizes its line to 0.
            Step::Break { .. } if in_parallel_since_loop => None,
            Step::Break { .. } => Some(Step::Break { line: 0 }),
            // A `times` is a fresh loop boundary: a `break` inside it is in scope
            // again, so the parallel-crossing flag resets to false.
            Step::Repeat { times, body } => Some(Step::Repeat {
                times: *times,
                body: normalize_steps(body, false),
            }),
            // Entering a parallel body sets the flag for its direct descendants.
            Step::InParallel { body } => Some(Step::InParallel {
                body: normalize_steps(body, true),
            }),
            // `if`/`in_worktree`/`in_sandbox` bodies do not change loop scope: a
            // break in them is governed by whatever enclosed the construct.
            Step::If {
                guard,
                body,
                else_body,
            } => Some(Step::If {
                guard: guard.clone(),
                body: normalize_steps(body, in_parallel_since_loop),
                else_body: normalize_steps(else_body, in_parallel_since_loop),
            }),
            Step::InWorktree { rev, body } => Some(Step::InWorktree {
                rev: rev.clone(),
                body: normalize_steps(body, in_parallel_since_loop),
            }),
            Step::InSandbox { name, body } => Some(Step::InSandbox {
                name: name.clone(),
                body: normalize_steps(body, in_parallel_since_loop),
            }),
            // `in_env` does not change loop/parallel scope: carry the flag through.
            // Binding lines are zeroed (the parser fills in real ones) so generated
            // and reparsed bindings compare equal, mirroring the `break` line idiom.
            Step::InEnv { bindings, body } => Some(Step::InEnv {
                bindings: bindings
                    .iter()
                    .map(|b| EnvBinding {
                        line: 0,
                        ..b.clone()
                    })
                    .collect(),
                body: normalize_steps(body, in_parallel_since_loop),
            }),
            leaf => Some(leaf.clone()),
        }
    }

    /// Serialize a list of workflow bodies into a complete config text, naming the
    /// workflows `w0`, `w1`, … so top-level names never collide.
    ///
    /// Every [`REF_WORKFLOWS`]/[`REF_AGENTS`] name is defined **after** the generated
    /// bodies — a reference resolves against the whole merged config, not the text
    /// above it — so the generated `w{i}` keep index `i` in the loaded config and a
    /// generated `run_workflow`/`run_agent` reference always resolves.
    fn ser_config(workflows: &[Vec<Step>]) -> String {
        let mut out = String::new();
        for (i, steps) in workflows.iter().enumerate() {
            out.push_str(&format!("workflow w{i} {{\n"));
            ser_steps(steps, &mut out);
            out.push_str("}\n");
        }
        for name in REF_WORKFLOWS {
            out.push_str(&format!("workflow \"{name}\" {{ run_cmd \"true\" }}\n"));
        }
        for name in REF_AGENTS {
            out.push_str(&format!("agent \"{name}\" {{ worker claude {{ }} }}\n"));
        }
        out
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: crate::DEFAULT_PROPTEST_CASES, max_shrink_iters: 2000, ..ProptestConfig::default() })]

        /// The lexer + parser never panic on bounded arbitrary input, and always
        /// terminate (the test returning is the termination witness). The alphabet
        /// includes the separator/encoding chars whose handling this task pins —
        /// CR, VT (U+000B), FF (U+000C), NBSP (U+00A0), and a BOM (U+FEFF) — so the
        /// property also guards the L113 non-terminating-lex fix.
        #[test]
        fn parser_never_panics_on_bounded_input(
            src in prop::string::string_regex("[ -~\n\t\r\u{0b}\u{0c}\u{a0}\u{feff}]{0,64}")
                .expect("valid regex")
        ) {
            let _ = load(&src);
        }

        /// Well-formed generated configs parse successfully and round-trip the exact
        /// structure that was generated.
        #[test]
        fn wellformed_configs_roundtrip(
            workflows in prop::collection::vec(arb_body(), 0..4)
        ) {
            // Normalize the generated bodies to well-formed, line-canonical form
            // (drop breaks that would escape a parallel; break lines → 0) so they
            // both load cleanly and compare structurally against the parsed result.
            let workflows: Vec<Vec<Step>> = workflows
                .iter()
                .map(|body| normalize_steps(body, false))
                .collect();
            let src = ser_config(&workflows);
            let result = load(&src);
            prop_assert!(
                result.is_ok(),
                "generated config failed to parse: {:?}\n--- source ---\n{}",
                result.as_ref().err(),
                src
            );
            let cfg = result.unwrap();
            // The generated bodies first, then `ser_config`'s reference definitions.
            prop_assert_eq!(cfg.workflows.len(), workflows.len() + REF_WORKFLOWS.len());
            for (i, expected) in workflows.iter().enumerate() {
                prop_assert_eq!(&cfg.workflows[i].name, &format!("w{i}"));
                // The parser fills in real break lines; re-zero them to compare
                // against the line-canonical generated steps.
                let parsed = normalize_steps(&cfg.workflows[i].steps, false);
                prop_assert_eq!(&parsed, expected);
            }
        }

        /// A `run_agent` call-site override round-trips the prompt, the optional
        /// `timeout`, and the kindless `worker { … }` overrides (ADR-0007 §4/§6):
        /// each re-reads verbatim from the parsed step. Settings *content* is
        /// compared (not source lines), since the generated tree carries no lines.
        /// Bounded: a handful of short, quote-safe values.
        #[test]
        fn run_agent_override_roundtrips(
            secs in proptest::option::of(0u64..1_000),
            model in proptest::option::of(safe_value()),
            skills in prop::collection::vec(safe_value(), 0..3),
        ) {
            let mut body = String::from("prompt \"go\"\n");
            if let Some(s) = secs {
                body.push_str(&format!("timeout {s}s\n"));
            }
            let mut worker = String::new();
            if let Some(m) = &model {
                worker.push_str(&format!("model \"{}\"\n", esc(m)));
            }
            if !skills.is_empty() {
                let joined = skills
                    .iter()
                    .map(|s| format!("\"{}\"", esc(s)))
                    .collect::<Vec<_>>()
                    .join(" ");
                worker.push_str(&format!("skills {joined}\n"));
            }
            if !worker.is_empty() {
                body.push_str(&format!("worker {{\n{worker}}}\n"));
            }
            let src = format!(
                "agent coder {{ worker claude {{ }} }}\nworkflow w {{\nrun_agent coder {{\n{body}}}\n}}\n"
            );
            let cfg = load(&src).expect("generated override config parses");
            let Step::RunAgent { over, .. } = &cfg.workflows[0].steps[0] else {
                panic!("expected a run_agent step");
            };
            prop_assert_eq!(&over.prompt, &Prompt::Inline("go".into()));
            prop_assert_eq!(over.timeout, secs.map(std::time::Duration::from_secs));
            prop_assert_eq!(over.worker.opt_scalar("model"), model.as_deref());
            // `skills` is promoted to the typed override field (ADR-0017 §3): a
            // present list lands in `over.skills` (Some), an absent one leaves it
            // None; the opaque worker tree no longer carries it.
            let expected_skills = if skills.is_empty() { None } else { Some(skills) };
            prop_assert_eq!(&over.skills, &expected_skills);
            prop_assert!(over.worker.list("skills").is_empty());
        }

        /// An agent's generic settings tree round-trips the scalar/list shapes the
        /// grammar fills it with from the **nested `worker <kind> { … }` block**: each present `model`/`effort` scalar and the `skills`
        /// list re-read verbatim from the parsed agent, and the kind word re-reads as
        /// `worker_kind`. Bounded: at most a handful of short, quote-safe values.
        #[test]
        fn agent_settings_tree_roundtrips(
            kind in proptest::option::of(ident()),
            model in proptest::option::of(safe_value()),
            effort in proptest::option::of(safe_value()),
            skills in prop::collection::vec(safe_value(), 0..3),
        ) {
            let mut inner = String::new();
            if let Some(m) = &model {
                inner.push_str(&format!("model \"{}\"\n", esc(m)));
            }
            if let Some(e) = &effort {
                inner.push_str(&format!("effort \"{}\"\n", esc(e)));
            }
            if !skills.is_empty() {
                let joined = skills
                    .iter()
                    .map(|s| format!("\"{}\"", esc(s)))
                    .collect::<Vec<_>>()
                    .join(" ");
                inner.push_str(&format!("skills {joined}\n"));
            }
            let kind_word = kind.as_deref().unwrap_or("");
            let src = format!("agent a {{\n  worker {kind_word} {{\n{inner}}}\n}}\n");
            let cfg = load(&src).expect("generated agent config parses");
            let agent = &cfg.agents[0];
            prop_assert_eq!(&agent.worker_kind, kind.as_deref().unwrap_or(""));
            prop_assert_eq!(agent.settings.opt_scalar("model"), model.as_deref());
            prop_assert_eq!(agent.settings.opt_scalar("effort"), effort.as_deref());
            // `skills` is the typed core field now (ADR-0017 §3): the space-list
            // round-trips through `agent.skills`, not the opaque settings tree.
            prop_assert_eq!(&agent.skills, &skills);
            prop_assert!(agent.settings.list("skills").is_empty());
        }

        /// A trigger's nested settings block round-trips the flag/value-plus-block
        /// shapes the generic grammar recognizes: a subset of bare-flag entries plus
        /// an optional value+block entry — whose scalar value and `at` block re-read
        /// verbatim as **separate parts** (ADR-0007 §2.3, no `to` fold).
        #[test]
        fn nested_settings_block_roundtrips(
            mark in any::<bool>(),
            archive in any::<bool>(),
            dest in proptest::option::of(safe_value()),
            bottom in any::<bool>(),
        ) {
            let mut actions = String::new();
            if mark {
                actions.push_str("mark_done\n");
            }
            if archive {
                actions.push_str("archive\n");
            }
            if let Some(d) = &dest {
                let pos = if bottom { "bottom" } else { "top" };
                actions.push_str(&format!("place \"{}\" {{ at {} }}\n", esc(d), pos));
            }
            // Entries are newline-separated (ADR-0007 §2.2): `source` sits on its
            // own line so its value is the lone `"b"`, not `"b" on_done` as a list.
            let src = format!(
                "service s {{ trigger ticker {{\nsource \"b\"\non_done {{\n{actions}}} }} }}\n"
            );
            let cfg = load(&src).expect("generated trigger config parses");
            let block = cfg.services[0]
                .trigger
                .settings
                .block("on_done")
                .expect("on_done is a block");
            prop_assert_eq!(block.flag("mark_done"), mark);
            prop_assert_eq!(block.flag("archive"), archive);
            match &dest {
                Some(d) => {
                    // The scalar value and the block are separate parts, no fold.
                    prop_assert_eq!(block.opt_scalar("place"), Some(d.as_str()));
                    let mv = block.block("place").expect("place carries a block");
                    prop_assert!(mv.opt_scalar("to").is_none());
                    prop_assert_eq!(
                        mv.opt_scalar("at"),
                        Some(if bottom { "bottom" } else { "top" })
                    );
                }
                None => prop_assert!(block.block("place").is_none()),
            }
        }
    }

    // --- service keys: `work_dir`/`run` are the only spellings -------------------
    //
    // The `root`/`on_trigger` aliases (and their non-fatal deprecation-warning
    // channel) were removed under the no-back-compat-before-1.0 ADR: both now fault
    // as plain unknown service keys, with no did-you-mean (edit distance 7/9 ≫ the
    // suggestion bound of 2). These lock that the preferred keys load with zero
    // warnings, the retired spellings are unknown-property faults, and `run` never
    // clashes with the `run_cmd`/`run_workflow` step verbs.

    /// Load a single in-memory main file, returning the config paired with any
    /// non-fatal warnings the load raised.
    fn load_with_warnings(src: &str) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load_with_warnings()
    }

    /// The `work_dir`/`run` keys load with **zero** warnings — there is no longer any
    /// deprecation channel to run.
    #[test]
    fn preferred_keys_load_without_warnings() {
        let (cfg, warnings) = load_with_warnings(
            r#"service s { trigger interval { } work_dir "/tmp"; run { run_cmd "true" } }"#,
        )
        .unwrap();
        assert!(warnings.is_empty(), "keys raise no warning: {warnings:?}");
        assert_eq!(cfg.services[0].root, std::path::PathBuf::from("/tmp"));
        assert_eq!(cfg.services[0].on_trigger.len(), 1);
    }

    /// The retired `root`/`on_trigger` spellings are now plain unknown service keys —
    /// the config fails to load, and the fault carries **no** did-you-mean
    /// (`suggestion: None`), because the edit distance to the nearest valid key
    /// (`work_dir`/`run`) is 7/9, far past the suggestion bound of 2.
    #[test]
    fn root_and_on_trigger_are_unknown_service_keys() {
        let err = load(r#"service s { trigger interval { } root "/x" run { run_cmd "true" } }"#)
            .unwrap_err();
        match err {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "root");
                assert_eq!(context, "service");
                assert_eq!(suggestion, None, "no rename-bridging hint: {suggestion:?}");
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }

        let err = load(
            r#"service s { trigger interval { } on_trigger { run_cmd "x" } run { run_cmd "true" } }"#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "on_trigger");
                assert_eq!(context, "service");
                assert_eq!(suggestion, None, "no rename-bridging hint: {suggestion:?}");
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    /// The settings `work_dir` path may be bare or quoted; both lower to the same
    /// `root` field — `work_dir /srv/app` == `work_dir "/srv/app"`.
    #[test]
    fn service_work_dir_accepts_bare_or_quoted() {
        let bare =
            load(r#"service s { trigger interval { } work_dir /srv/app; run { run_cmd "true" } }"#)
                .unwrap();
        let quoted = load(
            r#"service s { trigger interval { } work_dir "/srv/app"; run { run_cmd "true" } }"#,
        )
        .unwrap();
        assert_eq!(bare.services[0].root, std::path::PathBuf::from("/srv/app"));
        assert_eq!(quoted.services[0].root, bare.services[0].root);
    }

    /// `run` as a service property key does not clash with the `run_cmd` /
    /// `run_workflow` step verbs — they occupy a different grammar position (a
    /// step-body leading word vs. a service key). Both `run { run_cmd … }` and
    /// `run { run_workflow … }` parse to the expected step, with no warning.
    #[test]
    fn run_service_key_does_not_clash_with_run_step_verbs() {
        let (cfg, warnings) =
            load_with_warnings(r#"service s { trigger interval { } run { run_cmd "true" } }"#)
                .unwrap();
        assert!(warnings.is_empty());
        assert_eq!(
            cfg.services[0].on_trigger,
            vec![Step::RunCmd {
                cmd: "true".into(),
                timeout: None,
                detached: false
            }]
        );

        let (cfg, warnings) = load_with_warnings(
            r#"workflow ship { run_cmd "ship.sh" } service s { trigger interval { } run { run_workflow ship } }"#,
        )
        .unwrap();
        assert!(warnings.is_empty());
        assert_eq!(
            cfg.services[0].on_trigger,
            vec![Step::RunWorkflow {
                name: "ship".into()
            }]
        );
    }

    // --- panic-mode recovery (`parse_recovering`) ------------------------------

    /// Recover-parse a source string into its items, accumulated faults, and the
    /// stopped-early flag.
    fn recover(src: &str) -> (Vec<super::Item>, Vec<ConfigError>, bool) {
        let toks = crate::lexer::lex(src);
        let (parsed, errors, stopped) = super::parse_recovering(&toks);
        (parsed.items, errors, stopped)
    }

    #[test]
    fn recovering_collects_multiple_in_block_errors_in_source_order() {
        // AC A: two independent recoverable faults inside one block (separated by `;`)
        // are BOTH collected, in source order — the in-block sync point + cascade guard
        // resume after each without swallowing the second.
        let (_items, errors, stopped) = recover("workflow a { frobnicate; flooble }\n");
        assert!(!stopped, "a recoverable fault does not stop the scan");
        assert_eq!(errors.len(), 2, "{errors:?}");
        match (&errors[0], &errors[1]) {
            (
                ConfigError::UnknownStep { word: w0, .. },
                ConfigError::UnknownStep { word: w1, .. },
            ) => {
                assert_eq!(w0, "frobnicate");
                assert_eq!(w1, "flooble");
            }
            other => panic!("expected two UnknownStep in order, got {other:?}"),
        }
    }

    #[test]
    fn recovering_collects_errors_across_distinct_definitions() {
        // AC A: faults in distinct top-level definitions are all collected, in order,
        // with each definition still recognized (the top-level sync lands on the next
        // definition keyword).
        let (items, errors, stopped) =
            recover("workflow a { frobnicate }\nworkflow b { flooble }\nworkflow c { break }\n");
        assert!(!stopped);
        assert_eq!(errors.len(), 2, "{errors:?}");
        // All three workflows are still recognized (recovery resumes each definition).
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn recovering_stops_at_a_fatal_with_exactly_one_finding() {
        // AC B: a single missing `}` is a fatal `UnclosedBlock` — exactly ONE finding,
        // `stopped_early` set, and NO `expected …` phantom chain (the cascade guard /
        // fatal short-circuit). Asserted as `count == 1`.
        let (_items, errors, stopped) = recover("workflow a {\n  run_cmd \"x\"\n");
        assert!(stopped, "a fatal fault stops the scan");
        assert_eq!(
            errors.len(),
            1,
            "exactly one finding, no cascade: {errors:?}"
        );
        assert!(matches!(errors[0], ConfigError::UnclosedBlock { .. }));
    }

    #[test]
    fn recovering_stops_at_a_fatal_after_recovering_earlier_faults() {
        // A recoverable fault is collected, then a later fatal one stops the scan: the
        // recoverable finding survives, the fatal is last, and the flag is set.
        let (_items, errors, stopped) =
            recover("workflow a { frobnicate }\nworkflow b {\n  run_cmd \"x\"\n");
        assert!(stopped);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(matches!(errors[0], ConfigError::UnknownStep { .. }));
        assert!(errors[1].is_fatal(), "the last finding is the fatal one");
    }

    #[test]
    fn recovering_the_happy_path_is_byte_identical_to_parse() {
        // The additive-recovery regression lock: a valid file recover-parses with NO
        // faults, not stopped, and the same items the first-`Err` `parse` produces.
        let src = "workflow a { run_cmd \"x\" }\nworkflow b { break }\n";
        let (items, errors, stopped) = recover(src);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!stopped);
        let parsed = super::parse(&crate::lexer::lex(src)).expect("valid");
        assert_eq!(items.len(), parsed.items.len());
        assert_eq!(items.len(), 2);
    }

    /// The cascade guard suppresses a *repeat* of one desync, not the file's opening
    /// statement: with no sync point behind it there is no chain to kill. A recoverable
    /// top-level fault written as the **first** item used to be swallowed outright —
    /// `afkd validate` printed `✓` for a config the strict `load` refuses.
    ///
    /// Driven over the `namespace foo { }` spelling that is not real syntax (ADR-0072
    /// is `ns::name` only), which is exactly how an operator writes the mistake.
    #[test]
    fn recovering_records_a_fault_in_the_files_very_first_statement() {
        // Alone in the file: one finding, nothing lowered.
        let (items, errors, stopped) = recover("namespace ops { }\n");
        assert!(!stopped);
        assert!(items.is_empty(), "nothing lowers from a bad opener");
        assert!(
            matches!(
                errors.as_slice(),
                [ConfigError::UnknownDefinitionKind { word, line: 1, .. }] if word == "namespace"
            ),
            "{errors:?}"
        );
        // A non-ASCII name is the same fault — the guard keys off the cursor, not the
        // bytes.
        let (_items, errors, _) = recover("namespace \u{00fc}bung { }\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        // In a realistic file: the opening fault AND a later one are both reported, in
        // source order, with every well-formed definition around them still recognized.
        let (items, errors, stopped) = recover(concat!(
            "namespace ops {\n",
            "  service backup { trigger none }\n",
            "}\n",
            "service nightly {\n",
            "  trigger none\n",
            "  run { run_cmd \"backup.sh\" }\n",
            "}\n",
            ",\n",
            "workflow deploy { run_cmd \"ship\" }\n",
        ));
        assert!(!stopped);
        assert_eq!(items.len(), 2, "the service and the workflow still parse");
        assert!(
            matches!(
                errors.as_slice(),
                [
                    ConfigError::UnknownDefinitionKind { line: 1, .. },
                    ConfigError::StrayComma { line: 8 },
                ]
            ),
            "{errors:?}"
        );
        // The positive control: the same fault *below* a valid definition was always
        // reported — the fix widens nothing there.
        let (_items, errors, _) = recover("service a {\n  trigger none\n}\nnamespace ops { }\n");
        assert!(
            matches!(
                errors.as_slice(),
                [ConfigError::UnknownDefinitionKind { line: 4, .. }]
            ),
            "{errors:?}"
        );
    }

    /// `map` and `foreach` are top-level sync points like any definition, so a resync
    /// lands **on** the directive instead of walking past its balanced body to the next
    /// definition — and a fault inside it still surfaces.
    #[test]
    fn a_resync_lands_on_a_map_or_foreach_directive() {
        // `map M { }` is empty (a `MapEmpty` fault) and sits after a removed directive:
        // both findings survive.
        let (_items, errors, _stopped) = recover("sparkline_style bars\nmap M { }\n");
        assert!(
            matches!(
                errors.as_slice(),
                [
                    ConfigError::RemovedDirective { line: 1, .. },
                    ConfigError::MapEmpty { line: 2, .. },
                ]
            ),
            "{errors:?}"
        );
        // Same shape over `foreach`, whose body must hold definitions only.
        let (_items, errors, _stopped) =
            recover("sparkline_style bars\nforeach k in M { const x 1 }\n");
        assert!(
            matches!(
                errors.first(),
                Some(ConfigError::RemovedDirective { line: 1, .. })
            ),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ConfigError::ForeachBodyNotDefinition { line: 2 })),
            "the fault inside the overshot directive is reported: {errors:?}"
        );
        // The controls: each fault alone is reported, so the pairing above is about
        // where the resync lands, not about the faults themselves.
        let (_items, errors, _) = recover("map M { }\n");
        assert!(
            matches!(errors.as_slice(), [ConfigError::MapEmpty { line: 1, .. }]),
            "{errors:?}"
        );
        let (_items, errors, _) = recover("foreach k in M { const x 1 }\n");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ConfigError::ForeachBodyNotDefinition { line: 1 })),
            "{errors:?}"
        );
    }

    // --- the `plugin NAME { … }` block (ADR-0082 §1) ---------------------------

    /// Every [`Item::Plugin`] a source parses to, in order — the shared read-back the
    /// block's tests assert through.
    fn plugin_blocks(src: &str) -> Vec<PluginBlock> {
        super::parse(&crate::lexer::lex(src))
            .unwrap()
            .items
            .into_iter()
            .filter_map(|item| match item {
                super::Item::Plugin(pb) => Some(pb),
                _ => None,
            })
            .collect()
    }

    /// A `plugin NAME { … }` block's name survives **verbatim**, bare or quoted — and a
    /// scoped `@scope/leaf` name is **one** token rather than being sheared apart.
    ///
    /// The third case is a scoped name's:
    /// `is_token_boundary` breaks on neither `@` nor `/`, so the name arrives whole
    /// without a line of new machinery here.
    #[test]
    fn a_plugin_block_parses_with_a_bare_a_quoted_and_a_scoped_name() {
        for (src, name) in [
            ("plugin webui { port 8770 }", "webui"),
            // Quoted, for free through `read_name` — and holding a space and a wide
            // glyph, neither of which a bare word could carry.
            ("plugin \"媒体 web ui\" { port 8770 }", "媒体 web ui"),
            // The scoped spellings, bare. Neither `@` nor `/` is a token boundary.
            ("plugin @testplugs/webui { port 8770 }", "@testplugs/webui"),
            (
                "plugin \"@testplugs/webui\" { port 8770 }",
                "@testplugs/webui",
            ),
            // A name that is *only* punctuation the lexer does not break on, so a
            // regression that started splitting on either character shows up bare.
            ("plugin @a/b/c { }", "@a/b/c"),
        ] {
            let blocks = plugin_blocks(src);
            assert_eq!(blocks.len(), 1, "{src:?} parsed to {blocks:?}");
            assert_eq!(blocks[0].name, name, "{src:?}");
            assert_eq!(blocks[0].namespace, "", "{src:?} has no `::`");
            assert_eq!(blocks[0].line, 1, "{src:?}");
        }
    }

    /// The body is **opaque**: config-core recognizes no key inside it, so an empty block
    /// is well-formed and a body of keys it has never heard of — values, lists, nested
    /// blocks, a wide-glyph value — parses and is carried whole.
    #[test]
    fn a_plugin_block_body_is_opaque_and_may_be_empty() {
        // An empty body is the degenerate case a companion declaring no settings takes.
        let blocks = plugin_blocks("plugin webui { }");
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].settings.is_empty(), "{:?}", blocks[0].settings);

        // …and a rich one, none of whose keys the grammar knows.
        let blocks = plugin_blocks(concat!(
            "plugin @testplugs/webui {\n",
            "  port 8770\n",
            "  title \"媒体 — 監視サービス\"\n",
            "  allow 10.0.0.1 10.0.0.2 ::1\n",
            "  refresh 1m\n",
            "  tls {\n",
            "    cert \"/etc/ssl/web.pem\"\n",
            "    verify no\n",
            "  }\n",
            "}\n",
        ));
        assert_eq!(blocks.len(), 1);
        let settings = &blocks[0].settings;
        assert_eq!(settings.opt_scalar("port"), Some("8770"));
        assert_eq!(settings.opt_scalar("title"), Some("媒体 — 監視サービス"));
        assert_eq!(settings.list("allow"), vec!["10.0.0.1", "10.0.0.2", "::1"]);
        // A duration-shaped value is carried as the literal it was written as: the core
        // types nothing here, the plugin's manifest decides what `refresh` is.
        assert_eq!(settings.opt_scalar("refresh"), Some("1m"));
        let tls = settings.block("tls").expect("the nested block is carried");
        assert_eq!(tls.opt_scalar("cert"), Some("/etc/ssl/web.pem"));
        assert_eq!(tls.opt_scalar("verify"), Some("no"));
    }

    /// A nameless or a bodyless block faults **by shape**, through the same two cursor
    /// helpers every other named definition uses — the grammar writes no fault of its own.
    #[test]
    fn a_plugin_block_without_a_name_or_a_body_faults_by_shape() {
        let parse = |src: &str| {
            super::parse(&crate::lexer::lex(src))
                .err()
                .expect("a nameless or bodyless block is a hard fault")
        };
        assert!(
            matches!(
                parse("plugin { port 8770 }"),
                ConfigError::UnexpectedBrace { line: 1 }
            ),
            "{:?}",
            parse("plugin { port 8770 }")
        );
        // A bodyless `plugin NAME` runs out of tokens looking for its `{`.
        assert!(
            matches!(
                parse("plugin webui\n"),
                ConfigError::UnclosedBlock { line: 1 }
            ),
            "{:?}",
            parse("plugin webui\n")
        );
        // …and one whose next token is not a brace is the same shape fault a `sandbox`
        // gets there — `UnexpectedBrace`, naming the token that stood where `{` had to.
        assert!(
            matches!(
                parse("plugin webui 8770\n"),
                ConfigError::UnexpectedBrace { line: 1 }
            ),
            "{:?}",
            parse("plugin webui 8770\n")
        );
    }

    /// A `plugin` name splits its namespace like every other definition's — carried, not
    /// resolved — and a malformed one is the existing `MalformedName` fault.
    ///
    /// A real plugin name holds no `::` (it is a directory name), so the split is a no-op
    /// in practice; it is carried anyway so the block and every other definition can never
    /// disagree about what a name is.
    #[test]
    fn a_namespaced_plugin_name_splits_like_every_definition() {
        let blocks = plugin_blocks("plugin ops::webui { port 8770 }");
        assert_eq!(blocks[0].name, "ops::webui");
        assert_eq!(blocks[0].namespace, "ops");
        // Quoted, it is one atom and never splits (ADR-0072 §9).
        let blocks = plugin_blocks("plugin \"ops::webui\" { port 8770 }");
        assert_eq!(blocks[0].name, "ops::webui");
        assert_eq!(blocks[0].namespace, "");
        // An empty segment is the existing hard fault.
        for bad in ["::webui", "webui::", "a::::b"] {
            let err = super::parse(&crate::lexer::lex(&format!("plugin {bad} {{ }}\n")))
                .err()
                .expect("an empty name segment is a hard fault");
            assert!(
                matches!(&err, ConfigError::MalformedName { name, line: 1 } if name == bad),
                "{bad}: {err:?}"
            );
        }
    }

    /// `plugin` is a top-level **sync point**, so panic-mode recovery lands **on** a block
    /// rather than balancing straight past it — which would silently drop the block and
    /// every fault inside it.
    ///
    /// Shaped exactly like [`a_resync_lands_on_a_map_or_foreach_directive`], and standing
    /// proof that `"plugin"` is in `is_definition_keyword`'s set as well as
    /// `vocab::TOP_LEVEL_DIRECTIVES` — the two the helper's doc claims are equal.
    #[test]
    fn a_resync_lands_on_a_plugin_block() {
        // A removed directive on line 1, a block on line 2: the fault is reported **and**
        // the block still lands in `items` with its name and its settings.
        let (items, errors, _stopped) =
            recover("sparkline_style bars\nplugin @testplugs/webui { port 8770 }\n");
        assert!(
            matches!(
                errors.as_slice(),
                [ConfigError::RemovedDirective { line: 1, .. }]
            ),
            "{errors:?}"
        );
        match items.as_slice() {
            [super::Item::Plugin(pb)] => {
                assert_eq!(pb.name, "@testplugs/webui");
                assert_eq!(pb.settings.opt_scalar("port"), Some("8770"));
            }
            other => panic!(
                "the overshot block was dropped: {} items, none of them the block",
                other.len()
            ),
        }
        // …and a body-level fault **inside** the overshot block is still collected.
        let (_items, errors, _stopped) =
            recover("sparkline_style bars\nplugin webui { port 8770, 8771 }\n");
        assert!(
            matches!(
                errors.first(),
                Some(ConfigError::RemovedDirective { line: 1, .. })
            ),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ConfigError::StrayComma { line: 2 })),
            "the fault inside the block is reported: {errors:?}"
        );
        // The controls: each fault alone reports identically, so the pairing above is
        // about *where the resync lands*, not about the faults themselves.
        let (_items, errors, _) = recover("plugin webui { port 8770, 8771 }\n");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ConfigError::StrayComma { line: 1 })),
            "{errors:?}"
        );
        let (_items, errors, _) = recover("sparkline_style bars\n");
        assert!(
            matches!(
                errors.as_slice(),
                [ConfigError::RemovedDirective { line: 1, .. }]
            ),
            "{errors:?}"
        );
    }

    // --- const directives (ADR-0051) -------------------------------------------

    /// A `const NAME value…` parses to an [`Item::Const`] carrying the verbatim raw
    /// atoms — a bare word, a space-list, and a quoted-atom list alike — with a
    /// reference (`@OTHER`) still literal (resolution is a post-merge pass).
    #[test]
    fn const_directive_parses_to_its_raw_atoms() {
        let items = |src: &str| super::parse(&crate::lexer::lex(src)).unwrap().items;
        for (src, name, atoms) in [
            ("const MODEL opus", "MODEL", vec!["opus"]),
            (
                "const TOOLS Read Edit Bash",
                "TOOLS",
                vec!["Read", "Edit", "Bash"],
            ),
            (r#"const T "a" "b""#, "T", vec!["a", "b"]),
            ("const REF @OTHER", "REF", vec!["@OTHER"]),
        ] {
            match items(src).as_slice() {
                [super::Item::Const(c)] => {
                    assert_eq!(c.name, name);
                    assert_eq!(c.atoms, atoms);
                }
                other => panic!("expected one Item::Const, got {} items", other.len()),
            }
        }
    }

    /// A `const NAME` with no value atoms (newline/EOF after the name) faults at
    /// parse time as `ConstMissingValue` — the analogue of a bare `runs_dir`.
    #[test]
    fn const_without_a_value_faults() {
        assert!(matches!(
            load("const NAME"),
            Err(ConfigError::ConstMissingValue { .. })
        ));
        assert!(matches!(
            load("const NAME\nworkflow w { break }"),
            Err(ConfigError::ConstMissingValue { .. })
        ));
    }

    /// `sparkline_style` was removed from the DSL (ADR-0070): naming it faults at
    /// parse time as `RemovedDirective`, stamped with its line, whatever value (or
    /// no value) follows — the fix is "delete the line", not a bare unknown.
    #[test]
    fn sparkline_style_is_a_removed_directive() {
        assert!(matches!(
            load("sparkline_style block"),
            Err(ConfigError::RemovedDirective {
                word,
                line: 1,
            }) if word == "sparkline_style"
        ));
        // A bare `sparkline_style` (no value) faults the same way, not as a
        // missing-operand `UnexpectedTopLevel`.
        assert!(matches!(
            load("\nsparkline_style"),
            Err(ConfigError::RemovedDirective { line: 2, .. })
        ));
    }

    /// `const` is a **top-level-only** directive: inside a `service` core block it
    /// is an unknown property, and inside a vendor-blind `trigger` settings block it
    /// is just an ordinary stored key (no special treatment).
    #[test]
    fn const_is_recognized_only_at_the_top_level() {
        assert!(matches!(
            load(
                "service s {\n  trigger interval { every 1h }\n  \
                 run { run_cmd \"true\" }\n  const X 1\n}"
            ),
            Err(ConfigError::UnknownProperty { key, .. }) if key == "const"
        ));
        let cfg = load(
            "service s {\n  trigger interval { every 1h\nconst foo }\n  \
             run { run_cmd \"true\" }\n}",
        )
        .unwrap();
        assert_eq!(
            cfg.services[0].trigger.settings.opt_scalar("const"),
            Some("foo")
        );
    }

    // --- map directives (ADR-0061 §2/§3) ---------------------------------------

    /// A `map NAME { <key> <atom>… }` parses to an [`Item::Map`] with the key split
    /// off each entry's first atom and the value the rest, stored **raw** — a value
    /// atom `@{env:…}` or `@{OWNER}` rides through verbatim (resolution is a later
    /// pass), and a one-atom value is a scalar-shaped row.
    #[test]
    fn map_parses_to_keyed_entries() {
        let items = |src: &str| super::parse(&crate::lexer::lex(src)).unwrap().items;
        // `@{…}` is string-only (ADR-0051 §4: bare `@{` mis-lexes), so an
        // interpolated value atom is quoted, exactly as the ADR-0061 examples write.
        let src = "map repos {\n  \
                   blog \"@{env:AFKD_HOOK_BLOG}\"\n  \
                   docs-site \"@{OWNER}/docs\" \"@{REPOS}/docs\"\n\
                   }";
        match items(src).as_slice() {
            [super::Item::Map(m)] => {
                assert_eq!(m.name, "repos");
                assert_eq!(m.line, 1);
                assert_eq!(m.entries.len(), 2);

                assert_eq!(m.entries[0].key, "blog");
                assert_eq!(m.entries[0].value, vec!["@{env:AFKD_HOOK_BLOG}"]);
                assert_eq!(m.entries[0].line, 2);

                assert_eq!(m.entries[1].key, "docs-site");
                assert_eq!(m.entries[1].value, vec!["@{OWNER}/docs", "@{REPOS}/docs"]);
                assert_eq!(m.entries[1].line, 3);
            }
            other => panic!("expected one Item::Map, got {} items", other.len()),
        }
    }

    /// An empty `map NAME { }` faults at parse time as `MapEmpty`, located at the
    /// `map` keyword line — a `foreach` over nothing is almost certainly a mistake.
    #[test]
    fn map_without_entries_faults() {
        assert!(matches!(
            load("map repos { }"),
            Err(ConfigError::MapEmpty { name, line: 1 }) if name == "repos"
        ));
    }

    /// A bare key with no value (`blog` alone) faults as `MapEntryMissingValue`,
    /// naming the map, the key, and the offending entry's line — strict arity means
    /// every entry spells a value (ADR-0061 §3).
    #[test]
    fn map_entry_without_value_faults() {
        assert!(matches!(
            load("map repos {\n  blog\n}"),
            Err(ConfigError::MapEntryMissingValue { map, key, line: 2 })
                if map == "repos" && key == "blog"
        ));
    }

    /// Two entries sharing a key fault as `DuplicateMapKey`, reported against the
    /// second entry (with the first entry's line) — the key must be unique within
    /// the map (ADR-0061 §2).
    #[test]
    fn map_duplicate_key_faults() {
        assert!(matches!(
            load("map repos {\n  blog x\n  api y\n  blog z\n}"),
            Err(ConfigError::DuplicateMapKey {
                map,
                key,
                first_line: 2,
                second_line: 4,
            }) if map == "repos" && key == "blog"
        ));
    }

    /// A map name may be a quoted string (the slice-1 `expect_name` widening reaches
    /// the map arm): `map "weird name" { … }` parses with the decoded name.
    #[test]
    fn map_name_may_be_quoted() {
        let items = |src: &str| super::parse(&crate::lexer::lex(src)).unwrap().items;
        match items("map \"weird name\" {\n  k v\n}").as_slice() {
            [super::Item::Map(m)] => {
                assert_eq!(m.name, "weird name");
                assert_eq!(m.entries.len(), 1);
                assert_eq!(m.entries[0].key, "k");
                assert_eq!(m.entries[0].value, vec!["v"]);
            }
            other => panic!("expected one Item::Map, got {} items", other.len()),
        }
    }

    // --- namespaced definition names (ADR-0072 §1, landing 1/6) -----------------

    /// The namespace a parsed [`Item`] recorded, or `None` for a non-definition
    /// item.
    fn item_name_ns(item: &super::Item) -> Option<(&str, &str)> {
        match item {
            super::Item::Const(c) => Some((&c.name, &c.namespace)),
            super::Item::Map(m) => Some((&m.name, &m.namespace)),
            super::Item::Service(s) => Some((&s.name, &s.namespace)),
            super::Item::Workflow(w) => Some((&w.name, &w.namespace)),
            super::Item::Sandbox(b) => Some((&b.name, &b.namespace)),
            super::Item::Agent(a) => Some((&a.name, &a.namespace)),
            _ => None,
        }
    }

    /// A bare `ns::name` splits into `(namespace, full-name)` at **all six**
    /// definition sites — const, map, workflow, service, sandbox, agent. The name
    /// stays the whole literal (`ns::x`), so today's resolution is unchanged; the
    /// namespace is everything before the **last** `::`, at depth 1 and at depth 3
    /// (ADR-0073 §1: nesting is uncapped).
    #[test]
    fn a_namespaced_name_splits_at_all_six_definition_sites() {
        let src = "const ns::c 1\n\
                   map ns::m { k v }\n\
                   workflow ns::w { run_cmd \"true\" }\n\
                   service ns::s { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                   sandbox ns::b { network none }\n\
                   agent ns::a { worker claude { model \"opus\" } }";
        let parsed = super::parse(&crate::lexer::lex(src)).unwrap();
        let seen: Vec<(&str, &str)> = parsed.items.iter().filter_map(item_name_ns).collect();
        assert_eq!(
            seen,
            vec![
                ("ns::c", "ns"),
                ("ns::m", "ns"),
                ("ns::w", "ns"),
                ("ns::s", "ns"),
                ("ns::b", "ns"),
                ("ns::a", "ns"),
            ],
            "every definition site records the leading segment as its namespace",
        );

        // `service foo::bosse` loads, and the semantic constructs
        // that reach `Config` carry the namespace through the full lowering.
        let cfg = load(
            "service foo::bosse { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             workflow foo::flow { run_cmd \"true\" }\n\
             sandbox foo::box { network none }\n\
             agent foo::coder { worker claude { model \"opus\" } }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].name, "foo::bosse");
        assert_eq!(cfg.workflows[0].namespace, "foo");
        assert_eq!(cfg.sandboxes[0].namespace, "foo");
        assert_eq!(cfg.agents[0].namespace, "foo");

        // The same six sites record the **full parent
        // path**. The def side never required `IDENT`, so the namespace here is a
        // wide/combining/non-ASCII path — the adversarial half of the split.
        let deep = "räksmörgås::日本";
        let src = format!(
            "const {deep}::c 1\n\
             map {deep}::m {{ k v }}\n\
             workflow {deep}::w {{ run_cmd \"true\" }}\n\
             service {deep}::s {{ trigger interval {{ every 1h }} run {{ run_cmd \"true\" }} }}\n\
             sandbox {deep}::b {{ network none }}\n\
             agent {deep}::a {{ worker claude {{ model \"opus\" }} }}"
        );
        let parsed = super::parse(&crate::lexer::lex(&src)).unwrap();
        let seen: Vec<(&str, &str)> = parsed.items.iter().filter_map(item_name_ns).collect();
        let want: Vec<(String, &str)> = ["c", "m", "w", "s", "b", "a"]
            .iter()
            .map(|bare| (format!("{deep}::{bare}"), deep))
            .collect();
        assert_eq!(
            seen,
            want.iter()
                .map(|(name, ns)| (name.as_str(), *ns))
                .collect::<Vec<_>>(),
            "every definition site records the full parent path as its namespace",
        );

        // The load half at depth 3: nesting survives the full lowering too.
        let cfg = load(&format!(
            "service {deep}::bosse {{ trigger interval {{ every 1h }} run {{ run_cmd \"true\" }} }}\n\
             workflow {deep}::flow {{ run_cmd \"true\" }}\n\
             sandbox {deep}::box {{ network none }}\n\
             agent {deep}::coder {{ worker claude {{ model \"opus\" }} }}"
        ))
        .unwrap();
        assert_eq!(cfg.services[0].name, format!("{deep}::bosse"));
        assert_eq!(cfg.workflows[0].namespace, deep);
        assert_eq!(cfg.sandboxes[0].namespace, deep);
        assert_eq!(cfg.agents[0].namespace, deep);
    }

    /// A bare name with no `::` records an **empty** namespace and is otherwise
    /// byte-for-byte today's behaviour — the whole existing `.conf` corpus loading
    /// green (in `config_corpus`) covers the "everything still loads" half.
    #[test]
    fn a_bare_name_records_an_empty_namespace() {
        let src = "const c 1\n\
                   agent bosse { worker claude { model \"opus\" } }";
        let parsed = super::parse(&crate::lexer::lex(src)).unwrap();
        let seen: Vec<(&str, &str)> = parsed.items.iter().filter_map(item_name_ns).collect();
        assert_eq!(seen, vec![("c", ""), ("bosse", "")]);
    }

    /// Nesting is **uncapped** (ADR-0073 §1) — the inverse of the one-level cap
    /// this test used to lock. A name with two or more `::` parses at any depth, with
    /// everything before the last `::` as its namespace.
    #[test]
    fn a_deep_name_parses_uncapped() {
        let cfg = load(
            "service a::b::c { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                  service a::b::c::d::e { trigger interval { every 1h } run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].name, "a::b::c");
        assert_eq!(cfg.services[1].name, "a::b::c::d::e");

        // A different site (const) nests identically — the split is one shared seam —
        // and the namespace is the whole parent path, not just the leading segment.
        let parsed =
            super::parse(&crate::lexer::lex("const A::B::C 1\nconst A::B::C::D::E 2")).unwrap();
        let seen: Vec<(&str, &str)> = parsed.items.iter().filter_map(item_name_ns).collect();
        assert_eq!(
            seen,
            vec![("A::B::C", "A::B"), ("A::B::C::D::E", "A::B::C::D")]
        );
    }

    /// Any **empty segment** (`::x`, `x::`, `::`, `a::::b`) is a `MalformedName`
    /// fault — depth is free, an empty segment is not (ADR-0073 §1).
    #[test]
    fn an_empty_namespace_segment_is_a_malformed_name_fault() {
        for bad in ["::x", "x::", "::", "a::::b"] {
            let src = format!("sandbox {bad} {{ network none }}");
            assert!(
                matches!(load(&src), Err(ConfigError::MalformedName { ref name, .. }) if name == bad),
                "expected MalformedName for `{bad}`",
            );
        }
    }

    /// ADR-0072 §3 (step 2, superseding step 1's whole-name keying): duplicate
    /// detection keys on the **qualified pair** `(namespace, bare)`, so two
    /// `service foo::x` collide (`DuplicateDefinition`) while `foo::x`, a bare `x`,
    /// and `bar::x` are all distinct — including the adversarial quoted-global
    /// `"foo::x"` (namespace `""`, bare `foo::x`) beside the namespaced `foo::x`
    /// (namespace `foo`, bare `x`), the pair that collides only under full-literal
    /// keying.
    #[test]
    fn duplicate_detection_keys_on_the_qualified_pair() {
        let trig = "trigger interval { every 1h } run { run_cmd \"true\" }";
        let svc = |name: &str| format!("service {name} {{ {trig} }}");

        // Two `foo::x` share `(foo, x)` — a collision, reported on the full literal.
        assert!(matches!(
            load(&format!("{}\n{}", svc("foo::x"), svc("foo::x"))),
            Err(ConfigError::DuplicateDefinition { name, .. }) if name == "foo::x"
        ));

        // `foo::x` (`(foo, x)`), a bare `x` (`("", x)`), and `bar::x` (`(bar, x)`) are
        // three distinct keys — no collision.
        let cfg = load(&format!(
            "{}\n{}\n{}",
            svc("foo::x"),
            svc("x"),
            svc("bar::x")
        ))
        .unwrap();
        assert_eq!(cfg.services.len(), 3);

        // The adversarial pair: a quoted global `"foo::x"` (`("", "foo::x")`) and a
        // namespaced `foo::x` (`(foo, x)`) — a collision under the old full-literal
        // keying, distinct under `(namespace, bare)`.
        let cfg = load(&format!("{}\n{}", svc("\"foo::x\""), svc("foo::x"))).unwrap();
        assert_eq!(cfg.services.len(), 2);

        // The key is the **full** qualified pair, so
        // `a::b` (`("a", "b")`) and `a::b::c` (`("a::b", "c")`) are distinct defs,
        // while two `a::b::c` collide on the full path.
        let cfg = load(&format!("{}\n{}", svc("a::b"), svc("a::b::c"))).unwrap();
        assert_eq!(cfg.services.len(), 2);
        assert!(matches!(
            load(&format!("{}\n{}", svc("a::b::c"), svc("a::b::c"))),
            Err(ConfigError::DuplicateDefinition { name, .. }) if name == "a::b::c"
        ));

        // And §9's adversarial pair one level deeper: a quoted global `"a::b::c"`
        // (`("", "a::b::c")`) beside the nested `a::b::c` (`("a::b", "c")`).
        let cfg = load(&format!("{}\n{}", svc("\"a::b::c\""), svc("a::b::c"))).unwrap();
        assert_eq!(cfg.services.len(), 2);
    }

    /// A **quoted** definition name never splits — its `::` is literal
    /// content, not a separator — so `service "foo::bosse"` keeps today's behaviour
    /// (empty namespace, full decoded name) and a `"a::b::c"` that would nest as a
    /// bare word stays a flat global name.
    #[test]
    fn a_quoted_name_never_splits_its_namespace() {
        let items = |src: &str| super::parse(&crate::lexer::lex(src)).unwrap().items;
        match items("service \"foo::bosse\" { run { run_cmd \"true\" } }").as_slice() {
            [super::Item::Service(svc)] => {
                assert_eq!(svc.name, "foo::bosse");
                assert_eq!(svc.namespace, "");
            }
            other => panic!("expected one Item::Service, got {} items", other.len()),
        }
        // The deep form that nests as a bare word is a plain literal name when quoted.
        match items("workflow \"a::b::c\" { run_cmd \"true\" }").as_slice() {
            [super::Item::Workflow(wf)] => {
                assert_eq!(wf.name, "a::b::c");
                assert_eq!(wf.namespace, "");
            }
            other => panic!("expected one Item::Workflow, got {} items", other.len()),
        }
    }

    // --- foreach directives (ADR-0061 §4/§14) ----------------------------------

    /// A `foreach k v… in NAME { <definitions> }` parses to an [`Item::ForEach`] with
    /// the loop variables, the map name, and its body captured **un-stamped** — the
    /// `@{repo}` in a templated service name is kept verbatim for the loop pass.
    #[test]
    fn foreach_parses_to_an_item() {
        let items = |src: &str| super::parse(&crate::lexer::lex(src)).unwrap().items;
        let src = "foreach repo hook in repos {\n  \
                   service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                   }";
        match items(src).as_slice() {
            [super::Item::ForEach(fe)] => {
                assert_eq!(fe.vars, vec!["repo", "hook"]);
                assert_eq!(fe.map, "repos");
                assert_eq!(fe.line, 1);
                match fe.body.as_slice() {
                    [super::Item::Service(svc)] => assert_eq!(svc.name, "@{repo}"),
                    other => panic!("expected one Item::Service body, got {} items", other.len()),
                }
            }
            other => panic!("expected one Item::ForEach, got {} items", other.len()),
        }
    }

    /// Zero loop variables parse (`foreach in m { … }`) — the arity mismatch is the
    /// loop pass's to catch, not the grammar's.
    #[test]
    fn foreach_with_no_variables_parses() {
        let items = |src: &str| super::parse(&crate::lexer::lex(src)).unwrap().items;
        match items("foreach in m {\n  sandbox b { network none }\n}").as_slice() {
            [super::Item::ForEach(fe)] => {
                assert!(fe.vars.is_empty());
                assert_eq!(fe.map, "m");
            }
            other => panic!("expected one Item::ForEach, got {} items", other.len()),
        }
    }

    /// A `foreach` header that reaches its `{` without an `in <map>` faults as
    /// `ForEachMissingIn`, located at the `foreach` keyword line.
    #[test]
    fn foreach_missing_in_faults() {
        assert!(matches!(
            load("foreach repo hook {\n  service s { }\n}"),
            Err(ConfigError::ForEachMissingIn { line: 1 })
        ));
    }

    /// A non-definition body item — a `const`, or a nested `foreach` — faults as
    /// `ForeachBodyNotDefinition` against that item's line (ADR-0061 §14).
    #[test]
    fn foreach_body_non_definition_faults() {
        assert!(matches!(
            load("map m {\n  blog x\n}\nforeach repo hook in m {\n  const X 1\n}"),
            Err(ConfigError::ForeachBodyNotDefinition { line: 5 })
        ));
        // A nested `foreach` is likewise not a definition.
        assert!(matches!(
            load("foreach a b in m {\n  foreach c d in n { service s { } }\n}"),
            Err(ConfigError::ForeachBodyNotDefinition { line: 2 })
        ));
    }
}
