//! The configuration error type.
//!
//! Each variant carries the structured data a fault is about — line numbers,
//! names, paths. The `thiserror` `#[error("…")]` attribute owns the **canonical
//! one-line message**; the CLI's presentation layer (`render`) adds banner
//! styling on top of that message rather than re-phrasing the fault. So the
//! facts of a fault are phrased here, once, and only the styling lives in the
//! front-end. There are two loading surfaces:
//! [`load`](crate::ConfigLoaderBuilder::load) reports the **first** problem it
//! meets and stops, while
//! [`load_collecting`](crate::ConfigLoaderBuilder::load_collecting) recovers and
//! accumulates a [`Finding`](crate::Finding) per fault.
//!
//! Some "unknown keyword" faults also carry a **`suggestion`** — the nearest
//! valid keyword for that context, when one is a plausible typo. The set of
//! valid keywords is config-domain knowledge, so the suggestion is computed
//! where those keywords are known (the grammar/validation layer) and carried
//! here as data; [`ConfigError::suggestion`] exposes it so the renderer can
//! format a "did you mean …?" hint without re-deriving any key list.
//!
//! [`render_cycle`] formats an include chain for the `IncludeCycle` Display, so
//! it lives here beside the variant whose canonical message needs it.

use std::path::PathBuf;

use thiserror::Error;

/// Which leading-token shape a failed `if` guard hit, so the wording layer can
/// diagnose the specific fault without re-sniffing the `found` string:
/// - [`GuardLead::Word`] — a bareword that looks like a command but isn't a
///   guard command (e.g. `frobnicate`). The fix lists the guard commands, and a
///   "did you mean …?" when one is within a plausible edit distance.
/// - [`GuardLead::Str`] — the removed bare-string form (`if "test -f p"`). The
///   fix is the `run_cmd` migration.
/// - [`GuardLead::Other`] — a degenerate guard (an empty `{` or end of input),
///   with no steerable token; the fix is the same migration hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardLead {
    /// A bareword in guard position that is not one of the guard commands.
    Word,
    /// A bare string where the removed `if "<cmd>"` form used to sit.
    Str,
    /// No steerable token (an empty guard or end of input).
    Other,
}

/// Why an explicit `icon STRING` was rejected at load, so the wording layer can
/// diagnose the specific fault (mirroring [`GuardLead`]):
/// - [`IconFault::ControlChar`] — the value carries a control char (newline, tab,
///   NUL, C0/C1);
/// - [`IconFault::ZeroWidth`] — the value measures zero display cells (an empty
///   `icon ""` or a zero-width-only string);
/// - [`IconFault::TooWide`] — the value is wider than the icon cap, so it would
///   crowd the name out of the Service column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconFault {
    /// A control character in the value.
    ControlChar,
    /// A value measuring zero display cells.
    ZeroWidth,
    /// A value wider than the icon cap.
    TooWide,
}

/// Why an explicit `description STRING` was rejected at load, so the wording layer can
/// diagnose the specific fault (mirroring [`IconFault`]):
/// - [`DescriptionFault::ControlChar`] — the value carries a control char (newline and
///   tab included; the `About` band is one wrapped sentence, not a document);
/// - [`DescriptionFault::Empty`] — the value is empty or whitespace-only, so it would
///   draw a band with nothing in it;
/// - [`DescriptionFault::TooLong`] — the value is past the character cap, so the band
///   could only ever show it elided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptionFault {
    /// A control character in the value.
    ControlChar,
    /// An empty or whitespace-only value.
    Empty,
    /// A value past the description cap.
    TooLong,
}

/// A fault detected while loading or validating a configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The main configuration file could not be read (most commonly absent).
    ///
    /// A missing main file surfaces here as a
    /// structured fault rather than through the generic error path.
    #[error("could not read main configuration file: {path}")]
    ReadMainConfig {
        /// Path that could not be read.
        path: PathBuf,
    },

    /// A referenced (included) file could not be read.
    #[error("referenced file could not be read: {path}")]
    ReadInclude {
        /// Path that could not be read.
        path: PathBuf,
        /// Line of the `include` directive that referenced it (carried for a
        /// renderer that may want it; not part of the canonical message).
        line: usize,
    },

    /// An installed plugin's `afkd-plugin.toml` could not be read, parsed, or believed
    /// (ADR-0082 §9). Raised by the wiring layer's discovery walk over
    /// `<config dir>/plugins`, **never** by the config language: the manifest is not
    /// afkd's own DSL, so it carries no line — like the `include` faults above it
    /// locates by path, and `problem` is the whole complaint (the parser's own, with
    /// its line/column, or afkd's own refusal).
    ///
    /// A broken manifest is a *named* fault rather than a skipped directory: a config
    /// whose meaning depends on what is installed must never quietly mean something
    /// else because a manifest failed to load.
    #[error("plugin manifest: {path}: {problem}")]
    PluginManifest {
        /// The manifest file the fault is about — the location a `Finding` renders.
        path: PathBuf,
        /// What is wrong with it, worded as one line by whoever refused it.
        problem: String,
    },

    /// An `include` target carries a `*`/`?` wildcard somewhere other than its final
    /// path segment. Only the file name may be patterned: expansion is one directory
    /// listing per directive, never a tree walk, so a wildcard in a directory name has
    /// nothing to expand against. Reported instead of a silent mis-read, so the
    /// directive says what is wrong rather than reporting a file that never existed.
    /// Recoverable like [`Self::ReadInclude`]: the directive is skipped and the rest of
    /// the tree still validates.
    #[error("wildcard in a directory name: {pattern} (line {line})")]
    IncludeGlobInDirectory {
        /// The include target exactly as written, wildcards and all.
        pattern: String,
        /// Line of the `include` directive that carries it.
        line: usize,
    },

    /// A block was opened but never closed.
    #[error("unclosed block opened at line {line}")]
    UnclosedBlock {
        /// Line on which the unmatched `{` appears.
        line: usize,
    },

    /// A `}` that closes nothing, or a `{` where a statement was expected.
    #[error("unexpected brace at line {line}")]
    UnexpectedBrace {
        /// Line on which the stray brace appears.
        line: usize,
    },

    /// A top-level statement that is not a definition.
    #[error("unexpected statement at top level: {word} (line {line})")]
    UnexpectedTopLevel {
        /// The offending leading word.
        word: String,
        /// Line on which the statement appears.
        line: usize,
    },

    /// A top-level directive that has been removed from the DSL (e.g.
    /// `sparkline_style`). There is no replacement key — the feature is gone — so
    /// the only fix is to delete the line. Raised at parse time by the directive's
    /// dedicated arm, so both `load` and `validate` surface it; word-generic so a
    /// future removal reuses it.
    #[error("removed directive: {word} (line {line}) — delete this line")]
    RemovedDirective {
        /// The removed directive keyword.
        word: String,
        /// Line on which the directive appears.
        line: usize,
    },

    /// A definition with an unrecognized category keyword.
    #[error("unknown definition kind: {word} (line {line})")]
    UnknownDefinitionKind {
        /// The unrecognized category keyword.
        word: String,
        /// Line on which the definition appears.
        line: usize,
        /// The nearest valid definition kind, when `word` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A workflow or service body contained an unrecognized step.
    #[error("unknown step: {word} (line {line})")]
    UnknownStep {
        /// The unrecognized step keyword.
        word: String,
        /// Line on which the step appears.
        line: usize,
        /// The enclosing construct the step body belongs to, worded for the card
        /// (e.g. ``workflow `w` `` or ``service `s` ``). Carried so the located card
        /// can render ``unknown step `frobnicate` in workflow `w` `` — the `Display`
        /// one-liner (the run-path banner) does not use it.
        owner: String,
        /// The nearest valid step keyword, when `word` is a plausible typo.
        suggestion: Option<String>,
    },

    /// An unrecognized property key appeared inside a core block (`service` or
    /// `workflow-step`). A deliberate strictness rule: silently defaulting a
    /// typo'd key is a footgun, so it is a hard fault. (Agent- and
    /// trigger-level vendor keys are validated by their provider's
    /// `reject_unknown` instead, surfacing as [`Self::InvalidSetting`].)
    #[error("unknown property in {context} block: {key} (line {line})")]
    UnknownProperty {
        /// The unrecognized property key.
        key: String,
        /// Line on which the property appears.
        line: usize,
        /// The kind of block the property appeared in (e.g. `agent`, `trigger`).
        context: String,
        /// The nearest valid property key for this block, when `key` is a
        /// plausible typo.
        suggestion: Option<String>,
    },

    /// A `,` appeared in the source. Commas are not part of the grammar: lists
    /// are space-separated and entries are newline/`;`-separated (ADR-0007 §2.1).
    /// The `Comma` token is kept purely so this loud, fixable error replaces the
    /// silent misparse an `a, b` list would otherwise produce.
    #[error("lists are space-separated; separate entries with a newline or `;` (line {line})")]
    StrayComma {
        /// Line on which the stray comma appears.
        line: usize,
    },

    /// Two statements inside a `{ … }` block were packed onto one line with no
    /// separator between them. The statement terminator (`;`, a newline, or the
    /// closing `}`) is required between consecutive statements (ADR-0007 §2.2); a
    /// `;` is only needed to pack entries onto one line, but it *is* needed. The
    /// message names both the cause and the fix, and carries the abutting
    /// statement's line.
    #[error(
        "missing statement separator: entries on one line must be separated by \
         `;` or a newline (line {line})"
    )]
    MissingSeparator {
        /// Line of the second statement that lacked a leading separator.
        line: usize,
    },

    /// Step blocks (`times`/`if`/`in_worktree`/`in_sandbox`) nest past the parser's
    /// depth limit. A backstop against deeply nested input overflowing the
    /// recursive-descent stack; a clean fault rather than a process abort.
    #[error("nesting too deep at line {line}: exceeds the maximum of {limit}")]
    NestingTooDeep {
        /// Line of the opening brace that crossed the limit.
        line: usize,
        /// The maximum nesting depth allowed.
        limit: usize,
    },

    /// A service was declared without the required trigger.
    #[error("service {name} has no trigger")]
    ServiceWithoutTrigger {
        /// Name of the service missing a trigger.
        name: String,
        /// Line on which the service appears.
        line: usize,
    },

    /// Included files form a reference cycle.
    #[error("reference cycle through: {}", render_cycle(.chain))]
    IncludeCycle {
        /// The chain of paths the cycle passes through (closing back on itself).
        chain: Vec<PathBuf>,
    },

    /// Includes nest past the depth bound without forming a cycle. A backstop
    /// for pathological (but acyclic) nesting, mirroring [`Self::NestingTooDeep`]
    /// for step blocks; distinct from [`Self::IncludeCycle`], which is a true
    /// cycle.
    #[error("include nesting too deep at {path}: exceeds the maximum of {limit}")]
    IncludeTooDeep {
        /// Path whose inclusion would have crossed the depth bound.
        path: PathBuf,
        /// The maximum include nesting depth allowed.
        limit: usize,
    },

    /// A single-instance core property was declared twice in one definition: any
    /// service key written twice in a service, or any agent key twice in an agent
    /// — a scalar (`work_dir "/srv"`) as much as a block (`env { … }`). A hard
    /// error rather than a silent overwrite — duplicate configuration is far more
    /// likely a mistake than an intent.
    #[error(
        "duplicate `{keyword}` in {owner} `{name}`: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateBlock {
        /// The repeated property keyword (`work_dir`, `env`, `worker`, …).
        keyword: String,
        /// The kind of definition it appeared in (`agent` or `service`).
        owner: String,
        /// Name of the owning definition.
        name: String,
        /// Line of the first (kept) occurrence.
        first_line: usize,
        /// Line of the repeat.
        second_line: usize,
    },

    /// Two top-level definitions share the same name (a hard error).
    ///
    /// A name's identity ignores case, so the two spellings need not be equal:
    /// `service Afkd::x` and `service afkd::x` are one name, and the fault carries
    /// **both** authored spellings so the message can say so rather than claim a name
    /// was written twice.
    ///
    /// The one exception is a repeated `plugin NAME { … }` block (ADR-0082 §1), which
    /// raises this variant from its own byte-exact pass: a plugin name *is* a directory
    /// name, so `plugin WebUI` and `plugin webui` are two different plugins and never
    /// collide. Such a fault therefore always carries one spelling, and the
    /// "also spelled" tail never renders for it.
    #[error(
        "duplicate definition: {name} first defined at line {first_line}, \
         redefined at line {second_line}{}",
        also_spelled(name, first_name)
    )]
    DuplicateDefinition {
        /// The duplicated name, as the **repeat** spelled it.
        name: String,
        /// The name as the **first** definition spelled it — equal to `name` unless the
        /// two differ only in case.
        first_name: String,
        /// Line of the first definition.
        first_line: usize,
        /// Line of the redefinition.
        second_line: usize,
    },

    /// A `worker` or `trigger` selector named a kind no registered provider
    /// serves.
    ///
    /// Raised by the wiring layer's provider registry (ADR-0006 §6), not the
    /// grammar: the core stores the kind as an opaque string and only the
    /// vendor-aware app knows which kinds have a provider. One variant serves
    /// both selectors — `role` (`worker` / `trigger`) distinguishes them —
    /// mirroring the unified [`Self::DuplicateBlock`].
    #[error("unknown {role} kind: {kind} (line {line})")]
    UnknownKind {
        /// Which selector named the unknown kind (`worker` or `trigger`).
        role: String,
        /// The unrecognized kind token.
        kind: String,
        /// Line on which the selector appears.
        line: usize,
        /// The nearest registered kind for this `role`, when `kind` is a
        /// plausible typo. Computed from the registry's registered kinds.
        suggestion: Option<String>,
    },

    /// A `plugin NAME { … }` block named a plugin that is not installed (ADR-0082 §1).
    ///
    /// Raised by the wiring layer, not the grammar, for exactly the reason
    /// [`Self::UnknownKind`] is: the core stores the block's name as an opaque string
    /// and only the vendor-aware app knows what is under the plugins root. The
    /// suggestion is drawn from the **installed** names alone — a companion is
    /// configured by what is on this host, so naming a compiled-in kind would be a
    /// worse hint than none.
    #[error("unknown plugin: {name} (line {line})")]
    UnknownPlugin {
        /// The plugin the block named, verbatim.
        name: String,
        /// Line the `plugin` keyword appears on.
        line: usize,
        /// The nearest **installed** plugin name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `plugin NAME { … }` block named an installed plugin that is not a
    /// **companion** (ADR-0082 §1).
    ///
    /// A `plugin` block says "run this, with these settings", so it belongs to the one
    /// shape the daemon runs. A provider's settings are per *use* — two services may
    /// drive the same kind with different ones — and live in the `trigger`/`worker`
    /// block that names its kind; a conf pack's fragments are reached by an `include`.
    #[error("plugin {name} is a {shape}; only a companion takes a `plugin` block (line {line})")]
    PluginNotCompanion {
        /// The plugin the block named, verbatim.
        name: String,
        /// The shape it actually is (`provider` / `conf-pack`), as the manifest spells it.
        shape: String,
        /// Line the `plugin` keyword appears on.
        line: usize,
    },

    /// A `run_plugin NAME VERB` step named a verb the plugin's manifest does not
    /// declare (ADR-0082, amending §3).
    ///
    /// Raised by the wiring layer for the reason [`Self::UnknownPlugin`] is: the
    /// grammar keeps `run_plugin` closed and vendor-blind, so the *parse* is the same
    /// on every host and only the app, which reads the manifests, knows a plugin's
    /// declared vocabulary. The suggestion is drawn from that one plugin's declared
    /// verbs — no other plugin's verb would be a usable hint.
    #[error("unknown command `{verb}` on plugin {plugin} (line {line})")]
    UnknownPluginCommand {
        /// The plugin the step named, verbatim.
        plugin: String,
        /// The verb the step named, verbatim.
        verb: String,
        /// Line the `run_plugin` keyword appears on.
        line: usize,
        /// The nearest verb that plugin **declares**, when `verb` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `run_plugin NAME VERB` step named an installed plugin that is not a
    /// **provider** (ADR-0082, amending §3) — the mirror of [`Self::PluginNotCompanion`].
    ///
    /// Only a provider declares commands, so naming a companion or a conf pack here is
    /// a shape mistake, not a typo'd verb: reporting an unknown verb would send the
    /// operator hunting for a spelling that can never exist.
    #[error("plugin {name} is a {shape}; only a provider can supply a command (line {line})")]
    NotACommandProvider {
        /// The plugin the step named, verbatim.
        name: String,
        /// The shape it actually is (`companion` / `conf-pack`), as the manifest spells it.
        shape: String,
        /// Line the `run_plugin` keyword appears on.
        line: usize,
    },

    /// A `run_agent` call-site override's `worker { … }` named a kind (e.g.
    /// `worker other-worker { … }`). The worker kind is the agent's *type* and
    /// cannot be changed at the call site (ADR-0007 §4.2): in an override,
    /// `worker` is a
    /// kindless prop bag, so the kind word is simply absent from the grammar and
    /// writing one is a hard fault. A *definition* may still name a kind; only the
    /// override may not.
    #[error("cannot change an agent's worker kind at the call site (line {line})")]
    WorkerKindAtCallSite {
        /// Line on which the offending `worker <kind>` override appears.
        line: usize,
    },

    /// A `run_workflow NAME` step referenced a procedure that no top-level
    /// `workflow` definition declares.
    ///
    /// The exact shape of [`Self::UnknownSandbox`]: the reference is resolved at load
    /// against the defined workflows — local-first from the defining namespace, then
    /// global (ADR-0072 §3) — so a name that resolves nowhere is a fault here rather
    /// than an interpreter crash on the service's first run. Carries a "did you
    /// mean …?" candidate when a defined workflow name is a plausible typo, and the
    /// line `0` a step reference always reports (a `Step` records none).
    #[error("unknown workflow: {name} (line {line})")]
    UnknownWorkflow {
        /// The unresolved workflow name written at the reference site.
        name: String,
        /// Line on which the reference appears.
        line: usize,
        /// The nearest defined workflow name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `run_agent NAME` step referenced an agent that no top-level `agent`
    /// definition declares — [`Self::UnknownWorkflow`]'s twin, resolved and reported
    /// the same way.
    #[error("unknown agent: {name} (line {line})")]
    UnknownAgent {
        /// The unresolved agent name written at the reference site.
        name: String,
        /// Line on which the reference appears.
        line: usize,
        /// The nearest defined agent name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// An `in_sandbox NAME` scoping step referenced a confinement policy that no
    /// top-level `sandbox` definition declares (ADR-0008 §3 / ADR-0015 §2).
    ///
    /// A name-level reference fault, surfaced by the `validate` pass the same way
    /// as other missing-reference faults: it carries the source line and, when a
    /// defined sandbox name is a plausible typo of `name`, a "did you mean …?"
    /// candidate.
    #[error("unknown sandbox: {name} (line {line})")]
    UnknownSandbox {
        /// The unresolved sandbox name written at the reference site.
        name: String,
        /// Line on which the reference appears.
        line: usize,
        /// The nearest defined sandbox name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A service's `queue NAME` property referenced a lane that no top-level
    /// `queue` declaration declares.
    ///
    /// The exact shape of [`Self::UnknownSandbox`], and the reason the declaration
    /// exists at all: without it a typo would silently buy that service a private lane
    /// of one and the mutual exclusion — the whole point — would stop working with no
    /// diagnostic. Carries the `queue` key's own source line (which the key records,
    /// unlike a `sandbox` reference) and a "did you mean …?" candidate when a declared
    /// name is a plausible typo.
    #[error("unknown queue: {name} (line {line})")]
    UnknownQueue {
        /// The unresolved queue name written at the reference site.
        name: String,
        /// Line of the `queue` key the reference was written on.
        line: usize,
        /// The nearest declared queue name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `read_only`/`read_write` path inside a `sandbox` policy is **relative**
    /// (ADR-0015 §4). Sandbox paths must be absolute: a relative path has no
    /// well-defined anchor, and the hermetic load-time check (ADR-0010) cannot
    /// canonicalize one. Banning them outright eliminates the ambiguity class —
    /// a security boundary must be unambiguous. The fault names the sandbox, the
    /// key, and the offending path, with the policy line.
    #[error("sandbox `{sandbox}`: `{key}` path must be absolute, got `{path}` (line {line})")]
    RelativeSandboxPath {
        /// Name of the top-level `sandbox` whose policy holds the bad path.
        sandbox: String,
        /// The policy key the path appears under (`read_only` or `read_write`).
        key: String,
        /// The offending relative path.
        path: String,
        /// Line of the `sandbox` definition header (the policy's source line).
        line: usize,
    },

    /// A service declared a `work_dir` (or its deprecated alias `root`) that is
    /// **relative**. A working location must be absolute: a relative path has no
    /// well-defined anchor to resolve against (it depends on whatever the process
    /// CWD happens to be at runtime), and the hermetic load-time check (ADR-0010)
    /// canonicalizes nothing — so it is banned outright for the same early,
    /// deterministic-failure reason as [`Self::RelativeSandboxPath`]. The fault
    /// names the service, the offending path, and the declared key's source line.
    ///
    /// The message hard-codes the canonical `work_dir` spelling because both
    /// `work_dir` and `root` lower to one field; a `root` declaration reports
    /// `work_dir` (the preferred spelling the deprecation warning already steers
    /// toward), while `line` still points at the actual declaring token.
    #[error("service `{service}`: `work_dir` must be absolute, got `{path}` (line {line})")]
    RelativeServiceWorkDir {
        /// Name of the service whose declared work_dir is relative.
        service: String,
        /// The offending relative path (as written).
        path: String,
        /// Line of the declared `work_dir`/`root` key token.
        line: usize,
    },

    /// A `break` lexically inside an `in_parallel` body is not enclosed by a
    /// `times` *within* that body, so it would escape past the parallel boundary
    /// (ADR-0009 §5/§11).
    ///
    /// Crossing an `in_parallel` boundary with `break` is incoherent — there is no
    /// loop for it to target, and "break out of a concurrent sibling" has no
    /// meaning — so it is a load-time fault carrying the `break`'s source line, in
    /// the same diagnostics path as [`Self::StrayComma`]. The check is scoped to
    /// the **nearest enclosing loop**: a `break` inside a `times` that itself sits
    /// inside the parallel is fine; only a `break` whose nearest enclosing loop
    /// lies outside the parallel (or that has none) is rejected (§11).
    #[error("`break` inside `in_parallel` has no enclosing loop to target (line {line})")]
    BreakEscapesParallel {
        /// Source line of the offending `break`.
        line: usize,
    },

    /// An `env`/`in_env` binding declared a malformed environment variable name
    /// (ADR-0023). A name must match `[A-Za-z_][A-Za-z0-9_]*`; an empty name (e.g.
    /// a bare `pass` with no var) or one with a stray character is a load-time fault.
    #[error("invalid environment variable name `{name}` (line {line})")]
    BadEnvName {
        /// The malformed name as written (empty when none was given).
        name: String,
        /// Line of the offending binding.
        line: usize,
    },

    /// An `env`/`in_env` block declared the same environment variable name twice
    /// (ADR-0023). A hard error rather than a silent last-wins overwrite, matching
    /// the duplicate-block strictness elsewhere.
    #[error("duplicate environment binding `{name}` (line {line})")]
    DuplicateEnvKey {
        /// The duplicated name.
        name: String,
        /// Line of the repeated binding.
        line: usize,
    },

    /// A command-step prop carried a value that failed to parse — currently
    /// `run_cmd`'s `timeout` given a non-duration (`30x`, `abc`) or none at all.
    /// A load-time error rather than a silent default, matching the strictness of
    /// an undeclared prop (ADR-0037 / ADR-0033 §3).
    #[error("invalid {prop} value on {step}: `{value}` is not a {expected} (line {line})")]
    InvalidStepProp {
        /// The command step the prop appeared on (e.g. `run_cmd`).
        step: &'static str,
        /// The prop key whose value failed to parse (e.g. `timeout`).
        prop: String,
        /// The offending value as written (empty when none was given).
        value: String,
        /// The kind of value expected (e.g. `duration`).
        expected: String,
        /// Line on which the prop appears.
        line: usize,
    },

    /// A service-level property carried a value that failed to parse — currently the
    /// `autostart` boolean given a non-boolean (`maybe`), a quoted value, or none at
    /// all (ADR-0043). A load-time error rather than a silent default, matching the
    /// strictness of the step-level bool props (`detached`/`force`).
    #[error("invalid {prop} value on service: `{value}` is not a boolean (line {line})")]
    InvalidServiceProp {
        /// The service prop whose value failed to parse (e.g. `autostart`).
        prop: &'static str,
        /// The offending value as written (empty when none was given).
        value: String,
        /// Line on which the prop appears.
        line: usize,
    },

    /// A service's `instances` property named a count outside the accepted range
    /// (`1..=MAX_INSTANCES`), or an operand that is neither a whole number nor the
    /// word `auto` — including an absent one (ADR-0047). A load-time error in the same
    /// shape as the `autostart` prop fault above — a hard fault, not a warning,
    /// carrying the offending value and the authored line. It is a sibling of
    /// [`ConfigError::InvalidServiceProp`] rather than a reuse of it because that
    /// variant's message is hardcoded to "is not a boolean"; a numeric prop needs a
    /// numeric message.
    #[error(
        "invalid instances value on service: `{value}` must be `auto` or a whole number from 1 to {} (line {line})",
        crate::validate::MAX_INSTANCES
    )]
    InvalidInstances {
        /// The offending value as written (empty when none was given).
        value: String,
        /// Line on which the `instances` key appears.
        line: usize,
    },

    /// A service's `queue NAME { priority … }` bag named something that is not one of
    /// the three levels — including an absent value, and including a number, which is a
    /// rank rather than a level. A sibling of [`ConfigError::InvalidInstances`] for the
    /// same reason that one is a sibling of [`ConfigError::InvalidServiceProp`]: a
    /// closed word vocabulary needs its own message. Sited at the `priority` key's own
    /// line, not the service header, so a bag written across lines points at the prop.
    #[error("invalid queue priority: `{value}` must be `high`, `normal` or `low` (line {line})")]
    InvalidQueuePriority {
        /// The offending value as written (empty when none was given).
        value: String,
        /// Line on which the `priority` key appears.
        line: usize,
    },

    /// A top-level `queue NAME { parallelism … }` — or an `afkd_queue NAME { … }` step
    /// (ADR-0052 §11) — named a width outside the accepted range
    /// (`0..=MAX_QUEUE_PARALLELISM`), or an operand that is not a whole number at
    /// all — including an absent one. The [`ConfigError::InvalidInstances`] shape for the
    /// lane's own count, and split the same way: the grammar raises it for a bad *shape*
    /// at the `parallelism` key's line, and [`crate::validate`] for an out-of-range
    /// number at the **declaration's** line, which is the thing the operator edits.
    ///
    /// The step's half cites the **step's own** line for both halves, for the same
    /// reason: that is the line its author edits. Its whole bag is required, so the
    /// absent-value spelling (`value: ""`) covers a bagless `afkd_queue build` and an
    /// empty `{ }` alike.
    #[error(
        "invalid parallelism on queue `{name}`: `{value}` must be a whole number from 0 to {}, where 0 pauses the lane (line {line})",
        crate::validate::MAX_QUEUE_PARALLELISM
    )]
    InvalidQueueParallelism {
        /// The lane the offending declaration names.
        name: String,
        /// The offending value as written (empty when none was given).
        value: String,
        /// Line of the `parallelism` key (shape) or of the declaration (range).
        line: usize,
    },

    /// A definition took a name reserved for a service's `instances` copies — a fixed
    /// count's or an `instances auto` pool's (ADR-0047, lang-v2 §12.5). Expansion mints
    /// `<base>.0 … <base>.(N-1)` and an `auto` pool mints the same names at run time, so
    /// a hand-written `worker.1` beside `service worker { instances 2 }` would silently
    /// become a duplicate after the check for those has already run. Every mintable
    /// name, `<base>.0` to `<base>.9`, is reserved beside any service, not only an
    /// in-range one, so raising a count later can never collide silently; the
    /// reservation spans the one definition namespace, so a `workflow worker.1` is the
    /// same fault. Located at the offending definition — the one the operator renames —
    /// and naming the base's line.
    #[error(
        "reserved instance name: {name} at line {line} is minted by the copies of \
         {base}, declared at line {base_line}"
    )]
    ReservedInstanceName {
        /// The offending definition's name, as written.
        name: String,
        /// The name of the service whose copies reserve it.
        base: String,
        /// Line of that service's authored block.
        base_line: usize,
        /// Line of the offending definition.
        line: usize,
    },

    /// An explicit `icon STRING` carried a value the layout can't safely render: a
    /// control char, a zero-width value, or one wider than the cap
    /// ([`crate::validate::MAX_ICON_WIDTH`] display cells). Icons are arbitrary user
    /// text and the Service column budgets from the measured width, so a broken value
    /// is rejected at load rather than silently clipping the name. A recoverable
    /// semantic rejection carrying the offending value, the [`IconFault`], and the line.
    #[error("invalid icon on service: `{value}` ({}) (line {line})", fault_word(*fault))]
    InvalidIcon {
        /// The offending value as written.
        value: String,
        /// Which shape rule the value broke, selecting the diagnostic.
        fault: IconFault,
        /// Line on which the `icon` key appears.
        line: usize,
    },

    /// An explicit `description STRING` carried a value the `About` band can't render: a
    /// control char, an empty/whitespace-only value, or one past the cap
    /// ([`crate::validate::MAX_DESCRIPTION_LEN`] characters). The band is one wrapped
    /// sentence at the top of the info page, so a value that would draw nothing, break
    /// the band's rows, or only ever show elided is rejected at load rather than silently
    /// trimmed. A recoverable semantic rejection carrying the offending value, the
    /// [`DescriptionFault`], and the line.
    #[error(
        "invalid description on service: `{value}` ({}) (line {line})",
        description_fault_word(*fault)
    )]
    InvalidDescription {
        /// The offending value as written.
        value: String,
        /// Which shape rule the value broke, selecting the diagnostic.
        fault: DescriptionFault,
        /// Line of the service's block header.
        line: usize,
    },

    /// Two mutually-exclusive props were both set on one command step — currently
    /// `run_cmd`'s `detached` together with `timeout` (ADR-0040 OQ3). A detached
    /// step never waits, so a `timeout` deadline could never fire; rather than
    /// silently honour one and drop the other, the contradiction is a load-time
    /// fault. The line reports the second prop that completed the conflict, so the
    /// diagnostic points at the token that made the config contradictory.
    #[error("`{a}` and `{b}` cannot both be set on {step} (line {line})")]
    MutuallyExclusiveProps {
        /// The command step both props appeared on (e.g. `run_cmd`).
        step: &'static str,
        /// The first prop key (e.g. `detached`).
        a: &'static str,
        /// The second, conflicting prop key (e.g. `timeout`).
        b: &'static str,
        /// Line of the second prop that completed the contradiction.
        line: usize,
    },

    /// An `if` guard did not begin with a command keyword (ADR-0038). `lead`
    /// records which token shape was hit ([`GuardLead`]) so the wording layer can
    /// diagnose the specific fault: a bareword that isn't a guard command, the
    /// removed bare-string form, or a degenerate (empty) guard.
    #[error("if guard must begin with a command keyword, got {found} (line {line})")]
    GuardNotCommand {
        /// Which leading-token shape the guard hit, selecting the diagnostic.
        lead: GuardLead,
        /// The offending leading token, as labelled by `describe` (e.g. `frobnicate`
        /// for a bareword, `"cmd"` for a bare string, or `end of input`).
        found: String,
        /// Line of the offending guard.
        line: usize,
        /// The nearest **guard command** to a bareword lead ([`GuardLead::Word`]),
        /// when one is within a plausible edit distance — a "did you mean …?"
        /// candidate. `None` for the bare-string and degenerate leads.
        suggestion: Option<String>,
    },

    /// A guard command inside a boolean expression carried a `{ … }` prop bag
    /// (ADR-0053 §5). Within `&&`/`||`/`not`/parens a `{` only ever opens the
    /// if-body, so a bag there would be ambiguous; it is rejected rather than
    /// guessed at. The single-command guard form keeps its bag.
    #[error("a guard command inside a boolean expression cannot take a `{{ … }}` prop bag (line {line})")]
    GuardBagInCompound {
        /// Line of the offending `{`.
        line: usize,
    },

    /// A `(` opened in an `if` guard was never closed (ADR-0053 §2). A shape fault
    /// in the family of [`Self::UnclosedBlock`], but scoped to the guard expression
    /// — the statement's own braces may still balance.
    #[error("unclosed `(` in if guard (line {line})")]
    UnclosedGuardParen {
        /// Line of the unmatched `(`.
        line: usize,
    },

    /// The process-global top-level `runs_dir` directive was declared more than
    /// once (in one file or across an `include`). A hard error rather than a silent
    /// override — the run root is a single global choice — mirroring
    /// [`Self::DuplicateDefinition`]'s first + repeat reporting.
    #[error(
        "duplicate runs_dir directive: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateRunsDir {
        /// Line of the first (kept) directive.
        first_line: usize,
        /// Line of the repeated directive.
        second_line: usize,
    },

    /// The process-global top-level `bind { … }` block was declared more than once
    /// (in one file or across an `include`), ADR-0060. A hard error rather than a
    /// silent override — the server binds one address — mirroring
    /// [`Self::DuplicateRunsDir`].
    #[error(
        "duplicate bind block: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateBind {
        /// Line of the first (kept) block.
        first_line: usize,
        /// Line of the repeated block.
        second_line: usize,
    },

    /// The process-global top-level `top { … }` block was declared more than once
    /// (ADR-0060). A hard error, the exact twin of [`Self::DuplicateBind`].
    #[error(
        "duplicate top block: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateTop {
        /// Line of the first (kept) block.
        first_line: usize,
        /// Line of the repeated block.
        second_line: usize,
    },

    /// A vendor setting failed its provider's validation at wiring time.
    ///
    /// Vendor settings live in a generic settings tree the core never interprets
    /// (ADR-0006 §4/§6); each provider validates its own at construction and
    /// surfaces a bad one as this variant, so it gets the same structured banner
    /// — with a source line — as a syntax fault, before any service runs.
    #[error("invalid {kind} setting `{key}`: {problem} (line {line})")]
    InvalidSetting {
        /// The provider kind whose setting is bad (the worker or trigger kind).
        kind: String,
        /// The offending setting key.
        key: String,
        /// Line of the offending setting (`0` when the setting is absent).
        line: usize,
        /// Plain-language description of what is wrong (may include a hint).
        problem: String,
    },

    /// A required block was wholly absent from a definition: a `service` with no
    /// `run`/`on_trigger` body, or an `agent` with no `worker` block . An **empty-but-written** block satisfies the
    /// requirement (those bodies are legal); only a wholly-absent one is this fault.
    /// Recorded by the grammar (a `MissingBlock` signal) and raised by
    /// [`crate::validate`], the same accumulation phase as [`Self::ServiceWithoutTrigger`].
    #[error("{owner} {name} has no {block} block")]
    MissingRequiredBlock {
        /// The kind of definition the block is missing from (`service` or `agent`).
        owner: String,
        /// Name of the owning definition.
        name: String,
        /// The absent required block keyword (`run` or `worker`).
        block: &'static str,
        /// Line of the definition header the block should sit in.
        line: usize,
    },

    /// A `sandbox` definition declared no `network` and no `read_only`/`read_write`
    /// paths . afkd sandboxes are fail-closed,
    /// so an empty policy is the *most* restrictive — almost certainly an unfinished
    /// definition, and a real over-restriction on a service that thinks it is
    /// protected. A recoverable fault whose fix names the explicit deny form so a
    /// deliberate "deny everything" intent stays expressible. Raised by
    /// [`crate::validate`].
    #[error("sandbox {name} is empty")]
    EmptySandbox {
        /// Name of the empty sandbox.
        name: String,
        /// Line of the `sandbox` definition header.
        line: usize,
    },

    /// Two top-level `const` directives bound the same name — in one file or
    /// across an `include` (ADR-0051). Constants are immutable and
    /// un-shadowable, so a duplicate name is a hard error rather than a
    /// last-wins override, mirroring [`Self::DuplicateRunsDir`]'s
    /// first + repeat reporting. Raised by the const-substitution pass
    /// ([`crate::consts`]).
    #[error(
        "duplicate const `{name}`: first at line {first_line}, repeated at line {second_line}{}",
        also_spelled(name, first_name)
    )]
    DuplicateConst {
        /// The duplicated const name, as the **repeat** spelled it.
        name: String,
        /// The name as the **first** definition spelled it — equal to `name` unless the
        /// two differ only in case (a const name folds like any other name).
        first_name: String,
        /// Line of the first (kept) definition.
        first_line: usize,
        /// Line of the repeated definition.
        second_line: usize,
    },

    /// A `@NAME` or `@{NAME}` reference named no defined `const` (ADR-0051). A
    /// hard load error carrying a "did you mean …?" when a defined const name is
    /// a plausible typo, reusing `suggest::nearest` the same way as
    /// [`Self::UnknownSandbox`].
    #[error("undefined const `{name}` (line {line})")]
    UndefinedConst {
        /// The unresolved const name written at the reference site.
        name: String,
        /// Line on which the reference appears.
        line: usize,
        /// The nearest defined const name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `@{env:NAME}` reference named an environment variable that is unset or
    /// empty (ADR-0056). A hard load error, never an empty interpolation: the
    /// reference exists to carry credentials, and a silently-empty credential
    /// authenticates as nobody at the first poll instead of failing at `validate`.
    #[error("environment variable `{name}` is not set (line {line})")]
    UndefinedEnv {
        /// The variable name written inside `@{env:…}`.
        name: String,
        /// Line on which the reference appears.
        line: usize,
    },

    /// A `@{run:KEY}` reference in a **config-owned value** named a key that is not
    /// legal at that position (ADR-0064 as amended). The `run:` namespace stays literal
    /// through the const pass and is otherwise never resolved outside a vendor comment,
    /// so an unknown key would reach a child as literal text — a map access to a
    /// nonexistent key, hence a hard load fault. Raised by [`crate::validate`]'s
    /// `reject_illegal_run_refs`, which carries the keys `legal` for the position (the
    /// late-bind set `scratch_dir`/`name`, or the empty set where no `@{run:…}` binds)
    /// so the fault can name them, plus a `suggest::nearest` did-you-mean.
    #[error("`@{{run:{key}}}` is not a valid run reference here (line {line})")]
    IllegalRunRef {
        /// The referenced key, written inside `@{run:…}`.
        key: String,
        /// The keys legal at this position — empty where no `@{run:…}` reference binds.
        legal: Vec<String>,
        /// Line on which the reference appears.
        line: usize,
        /// The nearest legal key, when `key` is a plausible typo of one.
        suggestion: Option<String>,
    },

    /// A set of `const`s reference each other (or one references itself) with no
    /// fixpoint (ADR-0051). Reported once — naming the cycle members — rather
    /// than looping forever. Raised by [`crate::consts`].
    #[error("const reference cycle through: {}", .names.join(" -> "))]
    ConstCycle {
        /// The names forming the cycle, in resolution-stack order.
        names: Vec<String>,
        /// A representative member's definition line (for the card location).
        line: usize,
    },

    /// A `const` that resolves to a multi-atom **list** was used where a single
    /// value is required (ADR-0051): a `@{…}` string interpolation, or a
    /// single-string slot — a step operand, an `env` binding value, or a service
    /// `work_dir`. A list has no single-value form there; splice it with a bare
    /// `@NAME` in a list position instead.
    #[error("const `{name}` is a list, not a single value (line {line})")]
    ConstNotScalar {
        /// The list const used in a single-value slot.
        name: String,
        /// Line on which the reference appears.
        line: usize,
    },

    /// A config-body reference (`@NAME`/`@{NAME}` in a service / workflow / agent /
    /// sandbox / bind / top / runs_dir body) named a `const` declared **later in merged
    /// order** (ADR-0051): a config that names something before the reader has seen it
    /// is harder to follow, so a forward reference is a hard error against the
    /// **reference**. The direct analog of [`Self::MapUsedBeforeDeclared`] (ADR-0061 §7).
    /// The **definition** surface stays order-free — a `const` may reference a later
    /// `const` — so this never masks a [`Self::ConstCycle`]. Raised by [`crate::consts`].
    #[error("const `{name}` is used before it is declared (line {line})")]
    ConstReferencedBeforeDeclared {
        /// The const named before its `const` directive.
        name: String,
        /// Line on which the reference appears.
        line: usize,
    },

    /// A `const NAME` directive was written with no value atoms (ADR-0051) — the
    /// analogue of a bare `sparkline_style` with no value. A parse-time fault.
    #[error("const `{name}` has no value (line {line})")]
    ConstMissingValue {
        /// The name that was declared without a value.
        name: String,
        /// Line of the `const` keyword.
        line: usize,
    },

    /// A definition name that is a malformed `ns::name`: an empty `::`-separated
    /// segment (`::x`, `x::`, `::`, `a::::b`) (ADR-0073 §1). Nesting itself is
    /// uncapped — `a::b::c` is a name in namespace `a::b` — but every segment must
    /// be non-empty; anything else is a hard parse fault at the definition site.
    #[error("malformed name `{name}` (line {line})")]
    MalformedName {
        /// The offending bare definition name, as written.
        name: String,
        /// Line of the definition keyword.
        line: usize,
    },

    /// A `map NAME { }` directive with **zero entries** (ADR-0061 §3): a `foreach`
    /// over nothing yields nothing, almost certainly a mistake. A parse-time fault,
    /// reported against the `map` block line.
    #[error("map `{name}` has no entries (line {line})")]
    MapEmpty {
        /// The empty map's name.
        name: String,
        /// Line of the `map` keyword.
        line: usize,
    },

    /// A `map` entry written as a **bare key with no value** (ADR-0061 §3) — the
    /// analogue of a bare `const` with no value. Strict arity means every entry
    /// spells a value; a set-shaped `map` is deliberately out of scope. A parse-time
    /// fault, reported against the entry's line.
    #[error("map `{map}` entry `{key}` has no value (line {line})")]
    MapEntryMissingValue {
        /// The map the entry belongs to.
        map: String,
        /// The key written without a value.
        key: String,
        /// Line of the offending entry.
        line: usize,
    },

    /// Two entries in one `map` share a **key** (ADR-0061 §2): the key is what makes a
    /// map a map, and a duplicate breaks the well-defined per-entry lookup, so it is a
    /// hard error against the second entry's line. A parse-time fault.
    #[error(
        "duplicate key `{key}` in map `{map}`: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateMapKey {
        /// The map the key collides in.
        map: String,
        /// The duplicated key.
        key: String,
        /// Line of the first (kept) entry.
        first_line: usize,
        /// Line of the repeated entry.
        second_line: usize,
    },

    /// Two top-level `map` directives bound the same **name** — in one file or across
    /// an `include` (ADR-0061 §10). Map names are their own namespace, so this is
    /// map-vs-map only; a hard error mirroring [`Self::DuplicateConst`]'s first +
    /// repeat reporting. Raised post-merge by [`crate::validate`].
    #[error(
        "duplicate map `{name}`: first at line {first_line}, repeated at line {second_line}{}",
        also_spelled(name, first_name)
    )]
    DuplicateMap {
        /// The duplicated map name, as the **repeat** spelled it.
        name: String,
        /// The name as the **first** `map` spelled it — equal to `name` unless the two
        /// differ only in case.
        first_name: String,
        /// Line of the first (kept) `map`.
        first_line: usize,
        /// Line of the repeated `map`.
        second_line: usize,
    },

    /// Two definitions spell one **namespace** differently (a hard error).
    ///
    /// Namespaces are implicit — a namespace exists because a definition names it — so
    /// folding the comparisons alone would let `service Afkd::a` and `service afkd::b`
    /// resolve as one namespace while the dashboard drew two groups (a service's
    /// namespace is its tree bucket). Rejecting the pair is the guard rail for a case
    /// rename: half-renaming `afkd::` across files fails to load instead of silently
    /// splitting the tree. Raised per rung, so it catches a disagreement at any depth.
    #[error(
        "namespace `{namespace}` is also spelled `{first}`: first at line {first_line}, \
         again at line {line}"
    )]
    NamespaceCaseConflict {
        /// The namespace rung as the **later** definition spelled it.
        namespace: String,
        /// The same rung as the **first** definition spelled it.
        first: String,
        /// Line of the definition that fixed the first spelling.
        first_line: usize,
        /// Line of the definition that spelled it differently.
        line: usize,
    },

    /// A `foreach … in NAME` named a map that no `map NAME { … }` declares
    /// (ADR-0061 §7/§10). A hard load error carrying a "did you mean …?" when a
    /// defined map name is a plausible typo, reusing `suggest::nearest` exactly as
    /// [`Self::UndefinedConst`]. Reported against the `foreach` header. Raised by
    /// [`crate::loops`].
    #[error("undefined map `{name}` in foreach (line {line})")]
    UndefinedForeachMap {
        /// The unresolved map name written in the `foreach` header.
        name: String,
        /// Line of the `foreach` keyword.
        line: usize,
        /// The nearest defined map name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `@{MAP:key}` lookup named a `key` that the defined `map` does not hold
    /// (ADR-0061 §5/§10). A hard load error carrying a "did you mean …?" when a
    /// defined key of that map is a plausible typo, reusing `suggest::nearest`
    /// exactly as [`Self::UndefinedConst`]. Reported against the **reference**.
    /// Raised by [`crate::consts`] (the const pass gained the map namespace beside
    /// `env:`). A `@{env:key}` against an absent key is **not** this — it falls
    /// through to the real environment (map first, then env).
    #[error("undefined key `{key}` in map `{map}` (line {line})")]
    UndefinedMapKey {
        /// The map the key was looked up in.
        map: String,
        /// The unresolved key written inside `@{MAP:key}`.
        key: String,
        /// Line on which the reference appears.
        line: usize,
        /// The nearest defined key of `map`, when `key` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A `map` entry's atom count does not match the consuming `foreach`'s variable
    /// count (ADR-0061 §3): strict arity means every entry is exactly N atoms, N the
    /// loop-variable count. A mismatch in either direction is a hard error naming the
    /// offending **entry's** line (not the `foreach`). Raised by [`crate::loops`].
    #[error(
        "map `{map}` entry `{key}` has {found} atom(s), but the foreach binds \
         {expected} variable(s) (line {line})"
    )]
    ForeachArityMismatch {
        /// The map the entry belongs to.
        map: String,
        /// The offending entry's key.
        key: String,
        /// The `foreach`'s loop-variable count (the required atom count).
        expected: usize,
        /// The entry's actual atom count (key + value atoms).
        found: usize,
        /// Line of the offending entry.
        line: usize,
    },

    /// A `foreach` loop variable has the same name as a defined `const` (ADR-0061 §6):
    /// a loop variable takes N values across N iterations and must not silently shadow
    /// the immutable const namespace, so the overlap is a hard error against the
    /// `foreach` header. Raised by [`crate::loops`].
    #[error("foreach loop variable `{var}` shadows a defined const (line {line})")]
    LoopVarShadowsConst {
        /// The loop-variable name that collides with a const.
        var: String,
        /// Line of the `foreach` keyword.
        line: usize,
    },

    /// A `foreach` names a `map` declared **after** it in merged order (ADR-0061 §7):
    /// a map is data an author reads top-down, so a forward reference is a hard error
    /// against the `foreach` header — the deliberate divergence from order-independent
    /// `const`. Raised by [`crate::loops`].
    #[error("map `{name}` is used before it is declared (line {line})")]
    MapUsedBeforeDeclared {
        /// The map named before its `map` block.
        name: String,
        /// Line of the `foreach` keyword.
        line: usize,
    },

    /// A top-level `foreach` body holds an item that is not a definition (ADR-0061
    /// §14): only `service`/`workflow`/`agent`/`sandbox` may appear — a `const`,
    /// `map`, nested `foreach`, or `include` in the body is a hard error against the
    /// body item's line. A parse-time fault (the body reader recognizes only the four
    /// definition kinds).
    #[error("foreach body may only contain definitions (line {line})")]
    ForeachBodyNotDefinition {
        /// Line of the offending body item.
        line: usize,
    },

    /// A `foreach` header reached its `{` (or EOF) without an `in NAME` (ADR-0061 §4):
    /// the map to iterate was never named, so the directive's shape is unrecognizable.
    /// A parse-time shape fault, like `UnexpectedBrace`.
    #[error("foreach is missing its `in <map>` (line {line})")]
    ForEachMissingIn {
        /// Line of the `foreach` keyword.
        line: usize,
    },

    /// A `break` whose nearest enclosing loop is a workflow-body `foreach` (ADR-0061
    /// §9): a `foreach` expands to N **inline** steps, so a `break` inside it has no
    /// loop to bind to — it would silently bind to the enclosing `times`, which is not
    /// what the author wrote. A hard error against the `break` step. Raised by
    /// [`crate::loops`].
    #[error("break binds to a foreach, which has no loop to break (line {line})")]
    BreakBindsForeach {
        /// Line of the offending `break` step.
        line: usize,
    },

    /// A `foreach` nested inside another `foreach`'s body (ADR-0061 §14): nested loops
    /// are deferred as unneeded for the motivating case, so a `foreach` at any depth
    /// inside a `foreach` body is a hard error against the inner directive. Raised by
    /// [`crate::loops`].
    #[error("foreach may not be nested in another foreach (line {line})")]
    ForeachNested {
        /// Line of the nested `foreach` keyword.
        line: usize,
    },

    /// A per-service lifecycle verb was written with no `self | <name>` operand
    /// (ADR-0052 §3). A parse-time fault: the operand is required, so the step's
    /// shape is not recognizable without it.
    ///
    /// For `afkd_restart` the `suggestion` is `afkd_quit` — the
    /// migration pointer ADR-0052 §2 mandates, since the old daemon-wide keyword is
    /// now this per-service verb and a bare `afkd_restart` is exactly what an
    /// un-migrated config writes. It is named directly rather than computed by
    /// [`crate::suggest::nearest`] (the rename is far past the
    /// near-typo bound). The other three verbs carry no hint.
    #[error("`{step}` needs a `self` or service-name operand (line {line})")]
    MissingLifecycleOperand {
        /// The verb keyword written without an operand.
        step: &'static str,
        /// Line on which the verb appears.
        line: usize,
        /// The migration pointer for a bare `afkd_restart`; `None` for the rest.
        suggestion: Option<String>,
    },

    /// A per-service lifecycle verb named a service no `service` block defines
    /// (ADR-0052 §8). The name registry is static, so an unknown operand faults at
    /// load — mirroring [`Self::UnknownSandbox`], and carrying a "did you mean …?"
    /// when a defined service name is a plausible typo.
    #[error("unknown service: {name} (line {line})")]
    UnknownService {
        /// The unresolved service name written at the reference site.
        name: String,
        /// Line of the lifecycle step.
        line: usize,
        /// The nearest defined service name, when `name` is a plausible typo.
        suggestion: Option<String>,
    },

    /// A qualified reference `ns::name` whose **namespace** no definition of the
    /// resolved kind declares (ADR-0072 §8). Distinct from
    /// [`Self::UnknownSandbox`]/[`Self::UnknownService`], which fire when the
    /// namespace is known but the name in it is not. Kind-scoped: `kind` names the
    /// registry judged (`workflow`/`agent`/`sandbox`/`service`/`const`/`map`/`queue`),
    /// so `bar` may be unknown for sandboxes yet known for services. At n segments `namespace` is the
    /// **first unresolvable prefix** of the reference's namespace path and
    /// `suggestion` its nearest sibling namespace (ADR-0073 §3/§4).
    #[error("unknown namespace `{namespace}` for {kind} `{name}` (line {line})")]
    UnknownNamespace {
        /// The registry judged: `workflow`, `agent`, `sandbox`, `service`, `const`,
        /// `map`, or `queue`.
        kind: &'static str,
        /// The bare name written after the `::`.
        name: String,
        /// The unresolved namespace path: the shortest prefix that names nothing,
        /// so everything above it is real (ADR-0073 §3).
        namespace: String,
        /// Line of the reference (`0` for a step reference — `run_workflow`,
        /// `run_agent`, `in_sandbox` — and for the service `sandbox` property, none of
        /// which carry a line of their own; matching [`Self::UnknownSandbox`]). A
        /// service `queue` ref *does* carry its key's line and reports it.
        line: usize,
        /// The nearest sibling of `namespace` — a namespace at the same depth under
        /// the same parent — or `None` when no sibling is a plausible typo.
        suggestion: Option<String>,
    },

    /// `afkd_start self` (ADR-0052 §8): a `self` start is nonsense — the service
    /// executing the step is by definition already running — so it is rejected
    /// statically rather than dispatched into the `Start` guard's silent no-op.
    #[error("`afkd_start self` is meaningless: the service is already running (line {line})")]
    SelfStartNotAllowed {
        /// Line of the `afkd_start self` step.
        line: usize,
    },

    /// A lifecycle verb targeting the **executing service** asked to `wait true`
    /// (ADR-0052 §4/§8) — written as `self`, or by the service's own name inside its own
    /// body. The wait is **vacuous**: the terminal edge it would observe is the join of
    /// the very thread that is waiting, so it can only ever resolve as interrupted, never
    /// as completed. A barrier that cannot observe what it brackets is a lie in the
    /// config; rejected loudly at load, never silently flipped to `false`.
    #[error("`{step} self` cannot `wait`: it would wait on the body it runs in (line {line})")]
    SelfWaitNotAllowed {
        /// The verb keyword the `wait true` was written on.
        step: &'static str,
        /// Line of the offending prop.
        line: usize,
    },

    /// A lifecycle verb carried a `timeout` with no wait for it to bound (ADR-0052 §8):
    /// either an explicit `wait false`, or a target that is the executing service, whose
    /// `wait` defaults `false`. Dead config, exactly as `run_cmd`'s `detached` + `timeout`
    /// pair is ([`Self::MutuallyExclusiveProps`]) — accepting it would let the config
    /// surface promise a bound nothing applies.
    #[error("`{step}` cannot `timeout` without a wait to bound (line {line})")]
    TimeoutWithoutWait {
        /// The verb keyword the orphaned `timeout` was written on.
        step: &'static str,
        /// Line of the offending prop's step.
        line: usize,
    },

    /// A `keys { … }` block named a scope that no keymap scope declares (keybindings
    /// slice 1): the top-level block names are `global`/`overview`/`output`/`info`/
    /// `confirm`. A hard error rather than a silent no-op, mirroring
    /// [`Self::KeyUnknownAction`]. Raised by [`crate::keymap`].
    #[error("unknown keys scope `{scope}` (line {line})")]
    KeyUnknownScope {
        /// The unrecognized scope block name.
        scope: String,
        /// Line of the scope block.
        line: usize,
    },

    /// A `keys` scope bound an action the scope does not define (keybindings slice 1):
    /// e.g. `overview { service_strt s }`. The legal action set is the stock-default
    /// table, so an unknown action is a hard error, never a silent no-op. Raised by
    /// [`crate::keymap`].
    #[error("unknown keys action `{action}` in scope `{scope}` (line {line})")]
    KeyUnknownAction {
        /// The scope the unknown action was written in.
        scope: String,
        /// The unrecognized action name.
        action: String,
        /// Line of the action binding.
        line: usize,
    },

    /// A `keys` binding value was not a recognized key token (keybindings slice 1):
    /// not a named key (`up`/`enter`/…), a single printable char, or a `ctrl-<key>`
    /// chord. A hard error. Raised by [`crate::keymap`].
    #[error("unknown key token `{token}` (line {line})")]
    KeyUnknownToken {
        /// The unrecognized key token, verbatim.
        token: String,
        /// Line of the binding the token appears on.
        line: usize,
    },

    /// A `keys` binding value was a **sequence** — a quoted atom containing a space,
    /// like `"g g"` (keybindings slice 1). Single-step bindings only this slice; a
    /// sequence is a hard error, the door left open for a later slice. Raised by
    /// [`crate::keymap`].
    #[error("key sequences are not yet supported: `{atom}` (line {line})")]
    KeySequenceUnsupported {
        /// The space-containing atom that spelled a sequence.
        atom: String,
        /// Line of the binding the atom appears on.
        line: usize,
    },

    /// A `keys` binding spelled a `ctrl-` chord with an uppercase letter (`ctrl-U`).
    /// It reads as Ctrl+Shift+u, which no terminal encodes distinctly — Ctrl+u and
    /// Ctrl+Shift+u go down the wire as the same single byte — so the chord is a value
    /// no keystroke can construct, yet it renders as the working `Ctrl+U` in the footer.
    /// A hard error rather than a silent normalization to `ctrl-u`: the author asked for
    /// something afkd cannot see, and binding a *different* chord would hide that.
    /// Raised by [`crate::keymap`].
    #[error("ctrl chord `{chord}` must spell its key lowercase (line {line})")]
    KeyCtrlUppercase {
        /// The offending atom, verbatim (`ctrl-U`).
        chord: String,
        /// Line of the binding the chord appears on.
        line: usize,
    },

    /// One physical key was bound to two different actions **in one `keys` block**,
    /// in one dispatch scope (keybindings slice 1) — an author contradiction in one
    /// place, so a hard error. A cross-*block* steal is a warning
    /// ([`crate::ConfigWarning::KeySteal`]), not this. Raised by [`crate::keymap`].
    #[error(
        "key `{key}` is bound to both `{first}` and `{second}` in scope `{scope}` (line {line})"
    )]
    KeyCollision {
        /// The key bound twice, in DSL spelling (`ctrl-c`, `enter`).
        key: String,
        /// The first action the key was bound to.
        first: String,
        /// The second (colliding) action.
        second: String,
        /// The scope the collision is in (`overview`, `output.tree`).
        scope: String,
        /// Line of the second binding.
        line: usize,
    },

    /// A fault the config language v2 pipeline (`afkd_lang`, ADR-0083) reports: a
    /// load, name, type or schema error, or a construct the runtime model cannot hold
    /// (lang-v2 §18). Carried **already rendered** — the §18.1 block and its JSON object —
    /// because the source text a v2 diagnostic is rendered against lives in the loaded
    /// program, which is gone once the load returns. `Display` is the §18.1 headline,
    /// `file:line:col: error: message`, the one line a run-path or reload narration has
    /// room for.
    #[error("{}", headline(rendered))]
    Lang {
        /// The line the diagnostic starts on.
        line: usize,
        /// The message alone, without location or severity.
        message: String,
        /// The §18.1 text form: headline, source line, carets, hints and notes.
        rendered: String,
        /// The §18.1 JSON form, one compact object.
        json: String,
    },
}

/// The first line of a rendered §18.1 diagnostic: its `file:line:col: severity: message`
/// headline.
pub(crate) fn headline(rendered: &str) -> &str {
    rendered.lines().next().unwrap_or_default()
}

impl ConfigError {
    /// The nearest valid keyword for a mistyped-keyword fault, when a plausible
    /// candidate exists — `None` for every other fault and when no candidate is
    /// close enough.
    ///
    /// Exposed as data so the presentation layer can format a "did you mean …?"
    /// hint without knowing any of the valid key sets (that knowledge stays in
    /// the grammar/validation layer, which computed this value).
    pub fn suggestion(&self) -> Option<&str> {
        match self {
            ConfigError::UnknownProperty { suggestion, .. }
            | ConfigError::UnknownDefinitionKind { suggestion, .. }
            | ConfigError::UnknownKind { suggestion, .. }
            | ConfigError::UnknownPlugin { suggestion, .. }
            | ConfigError::UnknownPluginCommand { suggestion, .. }
            | ConfigError::UnknownWorkflow { suggestion, .. }
            | ConfigError::UnknownAgent { suggestion, .. }
            | ConfigError::UnknownSandbox { suggestion, .. }
            | ConfigError::UnknownQueue { suggestion, .. }
            | ConfigError::UnknownStep { suggestion, .. }
            | ConfigError::UndefinedConst { suggestion, .. }
            | ConfigError::UndefinedForeachMap { suggestion, .. }
            | ConfigError::UndefinedMapKey { suggestion, .. }
            | ConfigError::IllegalRunRef { suggestion, .. }
            | ConfigError::MissingLifecycleOperand { suggestion, .. }
            | ConfigError::UnknownService { suggestion, .. }
            | ConfigError::UnknownNamespace { suggestion, .. }
            | ConfigError::GuardNotCommand { suggestion, .. } => suggestion.as_deref(),
            _ => None,
        }
    }

    /// Whether this fault is **fatal**: a structural desync (brace balance lost),
    /// a nesting/include backstop, or an unreadable main file — nothing after it
    /// can be trusted, so the accumulating scan emits exactly this one finding,
    /// stops, and flags the report `stopped early`. Every other variant is
    /// **recoverable** (resync and keep collecting). This is the single source of
    /// truth for the fatal/recoverable split (the card's classification).
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            ConfigError::ReadMainConfig { .. }
                | ConfigError::UnclosedBlock { .. }
                | ConfigError::UnexpectedBrace { .. }
                | ConfigError::NestingTooDeep { .. }
                | ConfigError::IncludeCycle { .. }
                | ConfigError::IncludeTooDeep { .. }
        )
    }

    /// The source line this fault carries, or `None` for the **path-located**
    /// variants (`ReadMainConfig`/`ReadInclude`/`IncludeCycle`/`IncludeTooDeep`/
    /// `PluginManifest`),
    /// which locate by path not line — a [`Finding`](crate::Finding) then renders
    /// their location as the bare path (their card message already carries it).
    pub fn line(&self) -> Option<usize> {
        match self {
            ConfigError::ReadMainConfig { .. }
            | ConfigError::ReadInclude { .. }
            | ConfigError::IncludeCycle { .. }
            | ConfigError::IncludeTooDeep { .. }
            | ConfigError::PluginManifest { .. } => None,
            ConfigError::UnclosedBlock { line }
            | ConfigError::UnexpectedBrace { line }
            // Unlike the path-located include faults above, this one locates at the
            // directive: there is no resolved path to point at, only the pattern.
            | ConfigError::IncludeGlobInDirectory { line, .. }
            | ConfigError::UnexpectedTopLevel { line, .. }
            | ConfigError::RemovedDirective { line, .. }
            | ConfigError::UnknownDefinitionKind { line, .. }
            | ConfigError::UnknownStep { line, .. }
            | ConfigError::UnknownProperty { line, .. }
            | ConfigError::StrayComma { line }
            | ConfigError::MissingSeparator { line }
            | ConfigError::NestingTooDeep { line, .. }
            | ConfigError::ServiceWithoutTrigger { line, .. }
            | ConfigError::DuplicateBlock {
                second_line: line, ..
            }
            | ConfigError::DuplicateDefinition {
                second_line: line, ..
            }
            | ConfigError::UnknownKind { line, .. }
            | ConfigError::UnknownPlugin { line, .. }
            | ConfigError::PluginNotCompanion { line, .. }
            | ConfigError::UnknownPluginCommand { line, .. }
            | ConfigError::NotACommandProvider { line, .. }
            | ConfigError::WorkerKindAtCallSite { line }
            | ConfigError::UnknownWorkflow { line, .. }
            | ConfigError::UnknownAgent { line, .. }
            | ConfigError::UnknownSandbox { line, .. }
            | ConfigError::UnknownQueue { line, .. }
            | ConfigError::RelativeSandboxPath { line, .. }
            | ConfigError::RelativeServiceWorkDir { line, .. }
            | ConfigError::BreakEscapesParallel { line }
            | ConfigError::BadEnvName { line, .. }
            | ConfigError::DuplicateEnvKey { line, .. }
            | ConfigError::InvalidStepProp { line, .. }
            | ConfigError::InvalidServiceProp { line, .. }
            | ConfigError::InvalidInstances { line, .. }
            | ConfigError::InvalidQueuePriority { line, .. }
            | ConfigError::InvalidQueueParallelism { line, .. }
            | ConfigError::ReservedInstanceName { line, .. }
            | ConfigError::InvalidIcon { line, .. }
            | ConfigError::InvalidDescription { line, .. }
            | ConfigError::MutuallyExclusiveProps { line, .. }
            | ConfigError::GuardNotCommand { line, .. }
            | ConfigError::GuardBagInCompound { line }
            | ConfigError::UnclosedGuardParen { line }
            | ConfigError::DuplicateRunsDir {
                second_line: line, ..
            }
            | ConfigError::DuplicateBind {
                second_line: line, ..
            }
            | ConfigError::DuplicateTop {
                second_line: line, ..
            }
            | ConfigError::InvalidSetting { line, .. }
            | ConfigError::MissingRequiredBlock { line, .. }
            | ConfigError::EmptySandbox { line, .. }
            | ConfigError::DuplicateConst {
                second_line: line, ..
            }
            | ConfigError::UndefinedConst { line, .. }
            | ConfigError::UndefinedEnv { line, .. }
            | ConfigError::IllegalRunRef { line, .. }
            | ConfigError::ConstCycle { line, .. }
            | ConfigError::ConstNotScalar { line, .. }
            | ConfigError::ConstReferencedBeforeDeclared { line, .. }
            | ConfigError::ConstMissingValue { line, .. }
            | ConfigError::MalformedName { line, .. }
            | ConfigError::MapEmpty { line, .. }
            | ConfigError::MapEntryMissingValue { line, .. }
            | ConfigError::DuplicateMapKey {
                second_line: line, ..
            }
            | ConfigError::DuplicateMap {
                second_line: line, ..
            }
            | ConfigError::NamespaceCaseConflict { line, .. }
            | ConfigError::UndefinedForeachMap { line, .. }
            | ConfigError::UndefinedMapKey { line, .. }
            | ConfigError::ForeachArityMismatch { line, .. }
            | ConfigError::LoopVarShadowsConst { line, .. }
            | ConfigError::MapUsedBeforeDeclared { line, .. }
            | ConfigError::ForeachBodyNotDefinition { line }
            | ConfigError::ForEachMissingIn { line }
            | ConfigError::BreakBindsForeach { line }
            | ConfigError::ForeachNested { line }
            | ConfigError::MissingLifecycleOperand { line, .. }
            | ConfigError::UnknownService { line, .. }
            | ConfigError::UnknownNamespace { line, .. }
            | ConfigError::SelfStartNotAllowed { line }
            | ConfigError::SelfWaitNotAllowed { line, .. }
            | ConfigError::TimeoutWithoutWait { line, .. }
            | ConfigError::KeyUnknownScope { line, .. }
            | ConfigError::KeyUnknownAction { line, .. }
            | ConfigError::KeyUnknownToken { line, .. }
            | ConfigError::KeySequenceUnsupported { line, .. }
            | ConfigError::KeyCtrlUppercase { line, .. }
            | ConfigError::KeyCollision { line, .. }
            | ConfigError::Lang { line, .. } => Some(*line),
        }
    }

    /// The **location-free** worded body for the aligned findings card, phrased
    /// once here (mirroring [`ConfigWarning::deprecation_note`](crate::ConfigWarning)).
    /// It drops the `(line N)` the [`Display`] one-liner carries — the line lives in
    /// the card's `file:line` column instead — and re-words per the card's error
    /// catalogue. [`Display`] itself is unchanged (the run-path banner keeps its
    /// current strings).
    pub fn card_message(&self) -> String {
        match self {
            ConfigError::ReadMainConfig { path } => {
                format!("Main config not found: {}", path.display())
            }
            ConfigError::ReadInclude { path, .. } => {
                format!("Included file not found: {}", path.display())
            }
            ConfigError::PluginManifest { path, problem } => {
                format!("Plugin manifest {}: {problem}", path.display())
            }
            ConfigError::IncludeGlobInDirectory { pattern, .. } => {
                format!("Wildcard in a directory name: {pattern}")
            }
            ConfigError::UnclosedBlock { .. } => {
                "Unclosed block opened here — cannot check the rest of the file".to_string()
            }
            ConfigError::UnexpectedBrace { .. } => "Unexpected } (closes nothing)".to_string(),
            ConfigError::UnexpectedTopLevel { word, .. } => {
                if word == "include" {
                    "`include` target must be quoted".to_string()
                } else {
                    "Only a definition or a top-level directive may appear here".to_string()
                }
            }
            ConfigError::RemovedDirective { word, .. } => {
                format!("`{word}` was removed — delete this line")
            }
            ConfigError::UnknownDefinitionKind { word, .. } => {
                format!("Unknown definition kind `{word}`")
            }
            ConfigError::UnknownStep { word, owner, .. } => {
                format!("Unknown step `{word}` in {owner}")
            }
            ConfigError::UnknownProperty { key, context, .. } => {
                format!("Unknown property `{key}` in {context} block")
            }
            ConfigError::StrayComma { .. } => "Commas are not used here".to_string(),
            ConfigError::MissingSeparator { .. } => {
                "Two statements share a line with no separator".to_string()
            }
            ConfigError::NestingTooDeep { limit, .. } => {
                format!("Blocks nested past the max of {limit}")
            }
            ConfigError::ServiceWithoutTrigger { name, .. } => {
                format!("Service `{name}` has no trigger")
            }
            ConfigError::IncludeCycle { chain } => {
                format!("Include cycle: {}", render_cycle(chain))
            }
            ConfigError::IncludeTooDeep { path, limit } => {
                format!(
                    "Includes nested past the max of {limit}: {}",
                    path.display()
                )
            }
            ConfigError::DuplicateBlock {
                keyword,
                owner,
                name,
                first_line,
                second_line,
            } => format!(
                "`{owner}` `{name}` sets `{keyword}` twice (first line {first_line}, \
                 repeat line {second_line})"
            ),
            ConfigError::DuplicateDefinition {
                name,
                first_name,
                first_line,
                second_line,
            } if first_name != name => format!(
                "`{first_name}` and `{name}` are the same name \
                 (lines {first_line} and {second_line})"
            ),
            ConfigError::DuplicateDefinition {
                name,
                first_line,
                second_line,
                ..
            } => format!("`{name}` defined twice (lines {first_line} and {second_line})"),
            ConfigError::UnknownKind { role, kind, .. } => {
                format!("Unknown {role} kind `{kind}`")
            }
            ConfigError::UnknownPlugin { name, .. } => format!("Unknown plugin `{name}`"),
            ConfigError::PluginNotCompanion { name, shape, .. } => {
                format!("`{name}` is a {shape}; only a companion takes a `plugin` block")
            }
            ConfigError::UnknownPluginCommand { plugin, verb, .. } => {
                format!("Unknown command `{verb}` on plugin `{plugin}`")
            }
            ConfigError::NotACommandProvider { name, shape, .. } => {
                format!("`{name}` is a {shape}; only a provider can supply a command")
            }
            ConfigError::WorkerKindAtCallSite { .. } => {
                "A worker kind cannot be set in a `run_agent` override".to_string()
            }
            ConfigError::UnknownWorkflow { name, .. } => format!("Unknown workflow `{name}`"),
            ConfigError::UnknownAgent { name, .. } => format!("Unknown agent `{name}`"),
            ConfigError::UnknownSandbox { name, .. } => format!("Unknown sandbox `{name}`"),
            ConfigError::UnknownQueue { name, .. } => format!("Unknown queue `{name}`"),
            ConfigError::RelativeSandboxPath {
                sandbox, key, path, ..
            } => format!("Sandbox `{sandbox}`: {key} path `{path}` must be absolute"),
            ConfigError::RelativeServiceWorkDir { service, path, .. } => {
                format!("Service `{service}`: work_dir `{path}` must be absolute")
            }
            ConfigError::BreakEscapesParallel { .. } => {
                "`break` has no loop to target inside `in_parallel`".to_string()
            }
            ConfigError::BadEnvName { name, .. } => {
                if name.is_empty() {
                    "Invalid env var name (empty)".to_string()
                } else {
                    format!("Invalid env var name `{name}`")
                }
            }
            ConfigError::DuplicateEnvKey { name, .. } => format!("Env var `{name}` bound twice"),
            ConfigError::InvalidStepProp {
                step,
                prop,
                value,
                expected,
                ..
            } => format!("`{step}` {prop} `{value}` is not a {expected}"),
            ConfigError::InvalidServiceProp { prop, value, .. } => {
                format!("`{prop}` `{value}` is not a boolean")
            }
            ConfigError::InvalidInstances { value, .. } => {
                format!(
                    "Instances `{value}` must be `auto` or a whole number from 1 to {}",
                    crate::validate::MAX_INSTANCES
                )
            }
            ConfigError::InvalidQueuePriority { value, .. } => {
                format!("`priority` `{value}` is not a level")
            }
            ConfigError::InvalidQueueParallelism { name, value, .. } => {
                format!(
                    "Queue `{name}` parallelism `{value}` must be a whole number from 0 to {}, where 0 pauses the lane",
                    crate::validate::MAX_QUEUE_PARALLELISM
                )
            }
            ConfigError::ReservedInstanceName {
                name,
                base,
                base_line,
                ..
            } => format!("`{name}` is reserved by `{base}`'s copies (base at line {base_line})"),
            ConfigError::InvalidIcon { value, fault, .. } => {
                format!("Icon `{value}` is {}", fault_word(*fault))
            }
            ConfigError::InvalidDescription { value, fault, .. } => {
                format!(
                    "Description `{value}` is {}",
                    description_fault_word(*fault)
                )
            }
            ConfigError::MutuallyExclusiveProps { step, a, b, .. } => {
                format!("`{step}`: `{a}` and `{b}` conflict")
            }
            ConfigError::GuardNotCommand { lead, found, .. } => match lead {
                // A bareword that looks like a command but isn't a guard command —
                // name it, rather than the generic "must start with a command".
                GuardLead::Word => format!("`{found}` is not a guard command"),
                GuardLead::Str | GuardLead::Other => {
                    "`if` guard must start with a command".to_string()
                }
            },
            ConfigError::GuardBagInCompound { .. } => {
                "No prop bag on a guard inside `&&`/`||`/`not`/parens".to_string()
            }
            ConfigError::UnclosedGuardParen { .. } => "Unclosed `(` in `if` guard".to_string(),
            ConfigError::DuplicateRunsDir {
                first_line,
                second_line,
            } => format!("`runs_dir` set twice (lines {first_line} and {second_line})"),
            ConfigError::DuplicateBind {
                first_line,
                second_line,
            } => format!("`bind` block set twice (lines {first_line} and {second_line})"),
            ConfigError::DuplicateTop {
                first_line,
                second_line,
            } => format!("`top` block set twice (lines {first_line} and {second_line})"),
            ConfigError::InvalidSetting {
                kind, key, problem, ..
            } => format!("Invalid {kind} setting `{key}`: {problem}"),
            ConfigError::MissingRequiredBlock {
                owner, name, block, ..
            } => format!("`{owner}` `{name}` has no `{block}` block"),
            ConfigError::EmptySandbox { name, .. } => format!("Sandbox `{name}` is empty"),
            ConfigError::DuplicateConst {
                name,
                first_name,
                first_line,
                second_line,
            } if first_name != name => format!(
                "Consts `{first_name}` and `{name}` are the same name \
                 (lines {first_line} and {second_line})"
            ),
            ConfigError::DuplicateConst {
                name,
                first_line,
                second_line,
                ..
            } => format!("Const `{name}` defined twice (lines {first_line} and {second_line})"),
            ConfigError::UndefinedConst { name, .. } => format!("Undefined const `{name}`"),
            ConfigError::UndefinedEnv { name, .. } => {
                format!("Environment variable `{name}` is not set")
            }
            ConfigError::IllegalRunRef { key, .. } => {
                format!("`@{{run:{key}}}` is not a valid run reference here")
            }
            ConfigError::ConstCycle { names, .. } => {
                format!("Const cycle: {}", names.join(" -> "))
            }
            ConfigError::ConstNotScalar { name, .. } => {
                format!("Const `{name}` is a list, not a single value")
            }
            ConfigError::ConstReferencedBeforeDeclared { name, .. } => {
                format!("Const `{name}` used before it is declared")
            }
            ConfigError::ConstMissingValue { name, .. } => {
                format!("Const `{name}` has no value")
            }
            ConfigError::MalformedName { name, .. } => {
                format!("Malformed name `{name}`: every `::`-separated segment must be non-empty")
            }
            ConfigError::MapEmpty { name, .. } => format!("Map `{name}` has no entries"),
            ConfigError::MapEntryMissingValue { map, key, .. } => {
                format!("Map `{map}` entry `{key}` has no value")
            }
            ConfigError::DuplicateMapKey {
                map,
                key,
                first_line,
                second_line,
            } => format!(
                "Key `{key}` in map `{map}` defined twice (lines {first_line} and {second_line})"
            ),
            ConfigError::DuplicateMap {
                name,
                first_name,
                first_line,
                second_line,
            } if first_name != name => format!(
                "Maps `{first_name}` and `{name}` are the same name \
                 (lines {first_line} and {second_line})"
            ),
            ConfigError::DuplicateMap {
                name,
                first_line,
                second_line,
                ..
            } => format!("Map `{name}` defined twice (lines {first_line} and {second_line})"),
            ConfigError::NamespaceCaseConflict {
                namespace,
                first,
                first_line,
                line,
            } => format!(
                "`{namespace}` and `{first}` are the same namespace: \
                 first at line {first_line}, again at line {line}"
            ),
            ConfigError::UndefinedForeachMap { name, .. } => {
                format!("Undefined map `{name}` in `foreach`")
            }
            ConfigError::UndefinedMapKey { map, key, .. } => {
                format!("Undefined key `{key}` in map `{map}`")
            }
            ConfigError::ForeachArityMismatch {
                map,
                key,
                expected,
                found,
                ..
            } => {
                format!("Map `{map}` entry `{key}` has {found} atom(s), `foreach` binds {expected}")
            }
            ConfigError::LoopVarShadowsConst { var, .. } => {
                format!("`foreach` loop variable `{var}` shadows a const")
            }
            ConfigError::MapUsedBeforeDeclared { name, .. } => {
                format!("Map `{name}` used before it is declared")
            }
            ConfigError::ForeachBodyNotDefinition { .. } => {
                "`foreach` body may only contain definitions".to_string()
            }
            ConfigError::ForEachMissingIn { .. } => {
                "`foreach` is missing its `in <map>`".to_string()
            }
            ConfigError::BreakBindsForeach { .. } => {
                "`break` has no loop to bind to in a `foreach`".to_string()
            }
            ConfigError::ForeachNested { .. } => {
                "`foreach` may not nest another `foreach`".to_string()
            }
            ConfigError::MissingLifecycleOperand { step, .. } => {
                format!("`{step}` has no service operand")
            }
            ConfigError::UnknownService { name, .. } => format!("Unknown service `{name}`"),
            ConfigError::UnknownNamespace {
                kind, namespace, ..
            } => format!("Unknown namespace `{namespace}` (no {kind} defines it)"),
            ConfigError::SelfStartNotAllowed { .. } => {
                "`afkd_start self` is meaningless (it is already running)".to_string()
            }
            ConfigError::SelfWaitNotAllowed { step, .. } => {
                format!("`{step} self` cannot wait on itself")
            }
            ConfigError::TimeoutWithoutWait { step, .. } => {
                format!("`{step}`: `timeout` has no wait to bound")
            }
            ConfigError::KeyUnknownScope { scope, .. } => format!("Unknown keys scope `{scope}`"),
            ConfigError::KeyUnknownAction { scope, action, .. } => {
                format!("Unknown keys action `{action}` in `{scope}`")
            }
            ConfigError::KeyUnknownToken { token, .. } => format!("Unknown key token `{token}`"),
            ConfigError::KeySequenceUnsupported { atom, .. } => {
                format!("Key sequence `{atom}` is not yet supported")
            }
            ConfigError::KeyCtrlUppercase { chord, .. } => {
                format!("Ctrl chord `{chord}` must spell its key lowercase")
            }
            ConfigError::KeyCollision {
                key,
                first,
                second,
                scope,
                ..
            } => format!("Key `{key}` is bound to both `{first}` and `{second}` in `{scope}`"),
            // v2's own wording (§18.1), which a card shows as the rendered block.
            ConfigError::Lang { message, .. } => message.clone(),
        }
    }

    /// The `→ fix` hint for the aligned findings card, phrased once here (mirroring
    /// [`ConfigWarning::fix_note`](crate::ConfigWarning)). Empty when a fault has no
    /// actionable one-line fix (the renderer then omits the `→` column). For the
    /// suggestion-bearing variants it composes [`Self::suggestion`], so a
    /// "did you mean …?" flows into the fix column.
    pub fn fix_note(&self) -> String {
        // A "did you mean `X`?" hint, or empty when no candidate is close enough.
        let did_you_mean = || {
            self.suggestion()
                .map(|s| format!("Did you mean `{s}`?"))
                .unwrap_or_default()
        };
        match self {
            ConfigError::ReadMainConfig { .. } => "Create it, or pass a path".to_string(),
            ConfigError::ReadInclude { .. } => {
                "Path resolves relative to the including file".to_string()
            }
            ConfigError::PluginManifest { .. } => {
                "Fix the manifest, or remove the plugin directory".to_string()
            }
            ConfigError::IncludeGlobInDirectory { .. } => {
                "Only the file name may use * or ?".to_string()
            }
            ConfigError::UnclosedBlock { .. } => "Add a matching }".to_string(),
            ConfigError::UnexpectedBrace { .. } => {
                "Remove it, or open the block it should close".to_string()
            }
            ConfigError::UnexpectedTopLevel { word, .. } => {
                if word == "include" {
                    "Use `include \"selfdev.conf\"`".to_string()
                } else {
                    // The definition half is derived from the grammar's table; the
                    // directive half is `vocab::TOP_LEVEL_DIRECTIVES`, in that table's
                    // order — diff the literal against it when the vocabulary grows.
                    format!(
                        "Definitions: {}; directives: include, const, runs_dir, map, foreach, bind, top, keys, plugin",
                        crate::grammar::DEFINITION_KINDS.join(", ")
                    )
                }
            }
            ConfigError::RemovedDirective { .. } => "Remove the line".to_string(),
            ConfigError::UnknownDefinitionKind { .. } => {
                let hint = did_you_mean();
                let valid = "Valid: agent, service, workflow, sandbox, queue";
                if hint.is_empty() {
                    valid.to_string()
                } else {
                    format!("{hint} ({valid})")
                }
            }
            ConfigError::UnknownStep { .. }
            | ConfigError::UnknownProperty { .. }
            | ConfigError::UnknownKind { .. }
            | ConfigError::UnknownWorkflow { .. }
            | ConfigError::UnknownAgent { .. }
            | ConfigError::UnknownSandbox { .. }
            | ConfigError::UnknownQueue { .. } => did_you_mean(),
            ConfigError::StrayComma { .. } => {
                "Lists are space-separated; statements end with a newline or ;".to_string()
            }
            ConfigError::MissingSeparator { .. } => "Add ; or a newline between them".to_string(),
            ConfigError::NestingTooDeep { .. } => "Flatten via a named workflow".to_string(),
            ConfigError::ServiceWithoutTrigger { .. } => "Add a `trigger` block".to_string(),
            ConfigError::IncludeCycle { .. } => "Break the loop".to_string(),
            ConfigError::IncludeTooDeep { .. } => String::new(),
            ConfigError::DuplicateBlock { .. } | ConfigError::DuplicateEnvKey { .. } => {
                "Keep one".to_string()
            }
            ConfigError::DuplicateDefinition {
                name, first_name, ..
            }
            | ConfigError::DuplicateConst {
                name, first_name, ..
            }
            | ConfigError::DuplicateMap {
                name, first_name, ..
            } if first_name != name => PICK_ONE_SPELLING.to_string(),
            ConfigError::DuplicateDefinition { .. } => "Rename or remove one".to_string(),
            ConfigError::WorkerKindAtCallSite { .. } => {
                "Drop the kind; the override only tunes settings".to_string()
            }
            ConfigError::RelativeSandboxPath { .. }
            | ConfigError::RelativeServiceWorkDir { .. } => "Use an absolute path".to_string(),
            ConfigError::BreakEscapesParallel { .. } => {
                "Wrap it in a `times` loop, or remove it".to_string()
            }
            ConfigError::BadEnvName { .. } => "Names match [A-Za-z_][A-Za-z0-9_]*".to_string(),
            ConfigError::InvalidStepProp { expected, .. } => match expected.as_str() {
                "duration" => "Use e.g. 30s, 5m, 2h".to_string(),
                "boolean" => "Use yes/no/true/false".to_string(),
                _ => String::new(),
            },
            ConfigError::InvalidServiceProp { .. } => "Use yes/no/true/false".to_string(),
            ConfigError::InvalidInstances { .. } => {
                format!(
                    "Set instances to `auto`, or to 1–{}",
                    crate::validate::MAX_INSTANCES
                )
            }
            ConfigError::InvalidQueuePriority { .. } => "Use high, normal or low".to_string(),
            ConfigError::InvalidQueueParallelism { .. } => {
                format!(
                    "Use a whole number of runs at once, 0–{} (0 pauses the lane)",
                    crate::validate::MAX_QUEUE_PARALLELISM
                )
            }
            ConfigError::ReservedInstanceName { base, .. } => {
                format!("Rename it, or drop `instances` from `{base}`")
            }
            ConfigError::InvalidIcon { .. } => format!(
                "Use a short icon: 1–{} display cells, no control characters",
                crate::validate::MAX_ICON_WIDTH
            ),
            ConfigError::InvalidDescription { .. } => format!(
                "Write one sentence: 1–{} characters, no control characters",
                crate::validate::MAX_DESCRIPTION_LEN
            ),
            ConfigError::MutuallyExclusiveProps { b, .. } => {
                format!("A detached step never waits; drop `{b}`")
            }
            ConfigError::GuardNotCommand { lead, .. } => match lead {
                // Bareword lead: list the guard commands (the single source of
                // truth), leading with a "did you mean …?" when the typo is close
                // to one of them — mirroring the `UnknownDefinitionKind` arm.
                GuardLead::Word => {
                    let hint = did_you_mean();
                    let valid = format!(
                        "Guard commands: {}",
                        crate::grammar::COMMAND_KEYWORDS.join(", ")
                    );
                    if hint.is_empty() {
                        valid
                    } else {
                        format!("{hint} {valid}")
                    }
                }
                GuardLead::Str | GuardLead::Other => "Use: if run_cmd \"…\" { }".to_string(),
            },
            ConfigError::GuardBagInCompound { .. } => {
                "Give the command its bag as a single-command guard, or move it into the body"
                    .to_string()
            }
            ConfigError::UnclosedGuardParen { .. } => "Add the matching `)`".to_string(),
            ConfigError::DuplicateRunsDir { .. } => "Keep one".to_string(),
            ConfigError::DuplicateBind { .. } => "Keep one".to_string(),
            ConfigError::DuplicateTop { .. } => "Keep one".to_string(),
            // The provider's own suggestion is already folded into `problem`.
            ConfigError::InvalidSetting { .. } => String::new(),
            ConfigError::MissingRequiredBlock { block, .. } => match *block {
                "worker" => "Add a `worker <kind> { … }` block".to_string(),
                _ => format!("Add a `{block} {{ … }}` block"),
            },
            ConfigError::EmptySandbox { .. } => "An empty sandbox confines nothing new; \
                 write `network none` (+ any read_only/read_write) to state the policy"
                .to_string(),
            ConfigError::DuplicateConst { .. } => "Rename or remove one".to_string(),
            ConfigError::UndefinedConst { .. } => did_you_mean(),
            ConfigError::UndefinedEnv { name, .. } => {
                // The three names afkd injects per run land in the child env at spawn,
                // never in the daemon env at load — so `@{env:…}` to one of them is now a
                // plain `UndefinedEnv`, and the fix redirects to the right mechanism (the
                // migration hint of ADR-0056, riding the existing fix column, not an
                // alias). A config *value* names scratch
                // with `@{run:scratch_dir}`; the instance vars have no config-value
                // spelling and read from a body with `$AFKD_INSTANCE`.
                if name == crate::env::ENV_SCRATCH_DIR {
                    "Set by afkd per run; write `@{run:scratch_dir}` in a config value, \
                     or `$AFKD_SCRATCH_DIR` in a run_cmd/prompt body"
                        .to_string()
                } else if name == "AFKD_INSTANCE" || name == "AFKD_INSTANCE_COUNT" {
                    format!(
                        "Set by afkd per run; use `${name}` in a run_cmd/prompt body \
                         (it has no config-value spelling)"
                    )
                } else {
                    format!("Export `{name}`, or run afkd under e.g. `sops exec-env`")
                }
            }
            ConfigError::IllegalRunRef { legal, .. } => {
                // Name the keys legal *here* (the position's set), leading with a "did you
                // mean …?" when the typo is close to one — mirroring `UnknownDefinitionKind`.
                // An empty set is a position where no `@{run:…}` reference binds at all.
                if legal.is_empty() {
                    "No `@{run:…}` reference is legal here".to_string()
                } else {
                    let hint = did_you_mean();
                    let valid = format!("Valid: {}", legal.join(", "));
                    if hint.is_empty() {
                        valid
                    } else {
                        format!("{hint} {valid}")
                    }
                }
            }
            ConfigError::ConstCycle { .. } => "Break the loop".to_string(),
            ConfigError::ConstNotScalar { .. } => {
                "Splice a list with a bare `@NAME` in a list position".to_string()
            }
            ConfigError::ConstReferencedBeforeDeclared { .. } => {
                "Move the `const` above its use".to_string()
            }
            ConfigError::ConstMissingValue { .. } => {
                "Give it a value: `const NAME value`".to_string()
            }
            ConfigError::MalformedName { .. } => {
                "Write `a::b::name` — no empty segment".to_string()
            }
            ConfigError::MapEmpty { .. } => "Add at least one `<key> <value>…` entry".to_string(),
            ConfigError::MapEntryMissingValue { .. } => {
                "Give the key a value, or remove the entry".to_string()
            }
            ConfigError::DuplicateMapKey { .. } => "Rename or remove one".to_string(),
            ConfigError::DuplicateMap { .. } => "Rename or remove one".to_string(),
            ConfigError::NamespaceCaseConflict { .. } => PICK_ONE_SPELLING.to_string(),
            ConfigError::UndefinedForeachMap { .. } => did_you_mean(),
            ConfigError::UndefinedMapKey { .. } => did_you_mean(),
            ConfigError::ForeachArityMismatch { expected, .. } => {
                format!("Give the entry exactly {expected} atom(s) (key + value)")
            }
            ConfigError::LoopVarShadowsConst { .. } => {
                "Rename the loop variable, or the const".to_string()
            }
            ConfigError::MapUsedBeforeDeclared { .. } => {
                "Move the `map` above the `foreach`".to_string()
            }
            ConfigError::ForeachBodyNotDefinition { .. } => {
                "Keep only `service`/`workflow`/`agent`/`sandbox` in the body".to_string()
            }
            ConfigError::ForEachMissingIn { .. } => {
                "Write `foreach k v… in <map> { … }`".to_string()
            }
            ConfigError::BreakBindsForeach { .. } => {
                "Wrap the `break` in a `times`, or remove it".to_string()
            }
            ConfigError::ForeachNested { .. } => {
                "Flatten the loops; nested `foreach` is unsupported".to_string()
            }
            // A bare `afkd_restart` is far more likely an un-migrated daemon step
            // than a lifecycle verb missing its operand, so the migration pointer
            // leads; the other verbs get the operand's shape instead.
            ConfigError::MissingLifecycleOperand { step, .. } => {
                let hint = did_you_mean();
                if hint.is_empty() {
                    format!("Write `{step} self` or `{step} <service>`")
                } else {
                    hint
                }
            }
            ConfigError::UnknownService { .. } => did_you_mean(),
            // Mirror `UnknownNamespace` below: fold the nearest-installed hint with the
            // base note, which is the actionable half — the plugin has to be installed
            // before any block may configure it.
            ConfigError::UnknownPlugin { name, .. } => {
                let hint = did_you_mean();
                let base = format!("No plugin named `{name}` is installed");
                if hint.is_empty() {
                    base
                } else {
                    format!("{hint} ({base})")
                }
            }
            // The did-you-mean over the plugin's declared verbs is the whole note when
            // there is one; otherwise point at where the vocabulary is actually written,
            // which is the manifest and not afkd.
            ConfigError::UnknownPluginCommand { plugin, .. } => {
                let hint = did_you_mean();
                let base = format!("Plugin `{plugin}` declares no command by that name");
                if hint.is_empty() {
                    base
                } else {
                    format!("{hint} ({base})")
                }
            }
            // Shape-conditional, the mirror of `PluginNotCompanion` below: neither
            // non-provider shape has any command vocabulary at all, so each note says
            // what that shape *is* reached by instead.
            ConfigError::NotACommandProvider { shape, .. } => match shape.as_str() {
                "conf-pack" => "A conf pack's fragments are read by an `include` line".to_string(),
                _ => "A companion is run by a `plugin` block and speaks over the control \
                      socket"
                    .to_string(),
            },
            // Shape-conditional, because the two non-companion shapes are configured in
            // two different places and neither is a `plugin` block.
            ConfigError::PluginNotCompanion { shape, .. } => match shape.as_str() {
                "conf-pack" => "A conf pack's fragments are read by an `include` line".to_string(),
                _ => "A provider's settings go in the `trigger`/`worker` block that names \
                      its kind"
                    .to_string(),
            },
            ConfigError::UnknownNamespace {
                kind, namespace, ..
            } => {
                let hint = did_you_mean();
                let base = format!("No {kind} is defined in namespace `{namespace}`");
                if hint.is_empty() {
                    base
                } else {
                    format!("{hint} ({base})")
                }
            }
            ConfigError::SelfStartNotAllowed { .. } => {
                "Drop the step, or name another service".to_string()
            }
            ConfigError::SelfWaitNotAllowed { .. } => {
                "Drop `wait`; the wait could only ever observe its own body".to_string()
            }
            ConfigError::TimeoutWithoutWait { .. } => {
                "Drop `timeout`, or wait on another service".to_string()
            }
            ConfigError::KeyUnknownScope { .. } => {
                "Valid scopes: global, overview, output, info, confirm".to_string()
            }
            ConfigError::KeyUnknownAction { .. } => {
                "See examples/tour/top.afkd for the actions each scope binds".to_string()
            }
            ConfigError::KeyUnknownToken { .. } => {
                "Use a named key (up/enter/…), a printable char, or ctrl-<key>".to_string()
            }
            ConfigError::KeySequenceUnsupported { .. } => {
                "Bind a single key or one ctrl-<key> chord".to_string()
            }
            ConfigError::KeyCtrlUppercase { chord, .. } => format!(
                "Write `{}` — the terminal cannot distinguish Ctrl+Shift",
                chord.to_ascii_lowercase()
            ),
            ConfigError::KeyCollision { .. } => "Rebind one of the two actions".to_string(),
            // The hints ride inside the rendered block.
            ConfigError::Lang { .. } => String::new(),
        }
    }
}

/// The one fix note every case-collision fault offers — a duplicate definition, const
/// or map whose two spellings differ only in case, and a namespace spelled two ways.
/// The operator's move is the same in all four: settle on one spelling.
const PICK_ONE_SPELLING: &str = "Pick one spelling; names ignore case";

/// The trailing clause a duplicate-name [`Display`] carries when the two occurrences
/// spelled the name differently — names fold case, so the repeat may be
/// `Afkd::Develop` where the first was `afkd::develop`, and the one-liner has to name
/// the spelling that was kept. Empty when the two match, so every equal-spelling
/// message is byte-for-byte what it always was.
fn also_spelled(name: &str, first_name: &str) -> String {
    if name == first_name {
        String::new()
    } else {
        format!(" (first spelled `{first_name}`)")
    }
}

/// The per-fault clause naming why an [`ConfigError::InvalidIcon`] value was
/// rejected — shared by the [`Display`] one-liner and [`ConfigError::card_message`].
fn fault_word(fault: IconFault) -> &'static str {
    match fault {
        IconFault::ControlChar => "control character",
        IconFault::ZeroWidth => "zero-width",
        IconFault::TooWide => "too wide",
    }
}

/// The per-fault clause naming why an [`ConfigError::InvalidDescription`] value was
/// rejected — shared by the [`Display`] one-liner and [`ConfigError::card_message`],
/// exactly as [`fault_word`] is for the icon.
fn description_fault_word(fault: DescriptionFault) -> &'static str {
    match fault {
        DescriptionFault::ControlChar => "control character",
        DescriptionFault::Empty => "empty",
        DescriptionFault::TooLong => "too long",
    }
}

fn render_cycle(chain: &[PathBuf]) -> String {
    chain
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(" -> ")
}

#[cfg(test)]
mod tests {
    //! Cover the data-only behavior this module owns: which faults expose a
    //! "did you mean …?" candidate via [`ConfigError::suggestion`], and the
    //! include-chain rendering inside the [`ConfigError::IncludeCycle`] message.

    use super::*;

    /// Every keyword-typo fault forwards its carried candidate through
    /// `suggestion`, and every other fault answers `None`.
    #[test]
    fn suggestion_is_exposed_only_by_keyword_typo_faults() {
        // The four "unknown keyword + suggestion" carriers each forward it.
        assert_eq!(
            ConfigError::UnknownProperty {
                key: "modle".into(),
                line: 1,
                context: "agent".into(),
                suggestion: Some("model".into()),
            }
            .suggestion(),
            Some("model"),
        );
        assert_eq!(
            ConfigError::UnknownDefinitionKind {
                word: "agnet".into(),
                line: 1,
                suggestion: Some("agent".into()),
            }
            .suggestion(),
            Some("agent"),
        );
        assert_eq!(
            ConfigError::UnknownKind {
                role: "worker".into(),
                kind: "claud".into(),
                line: 1,
                suggestion: Some("claude".into()),
            }
            .suggestion(),
            Some("claude"),
        );
        assert_eq!(
            ConfigError::UnknownSandbox {
                name: "repoonly".into(),
                line: 1,
                suggestion: Some("repo-only".into()),
            }
            .suggestion(),
            Some("repo-only"),
        );
        assert_eq!(
            ConfigError::UnknownStep {
                word: "run_agnt".into(),
                line: 1,
                owner: "workflow `w`".into(),
                suggestion: Some("run_agent".into()),
            }
            .suggestion(),
            Some("run_agent"),
        );

        assert_eq!(
            ConfigError::MissingLifecycleOperand {
                step: "afkd_restart",
                line: 1,
                suggestion: Some("afkd_quit".into()),
            }
            .suggestion(),
            Some("afkd_quit"),
        );
        assert_eq!(
            ConfigError::UnknownService {
                name: "nightlyy".into(),
                line: 1,
                suggestion: Some("nightly".into()),
            }
            .suggestion(),
            Some("nightly"),
        );
        // `UnknownNamespace` carries a suggestion slot too (its nearest sibling
        // namespace); a set value is exposed like every sibling typo-fault.
        assert_eq!(
            ConfigError::UnknownNamespace {
                kind: "service",
                name: "svc".into(),
                namespace: "far".into(),
                line: 1,
                suggestion: Some("foo".into()),
            }
            .suggestion(),
            Some("foo"),
        );

        // A carrier with no candidate answers None.
        assert_eq!(
            ConfigError::UnknownStep {
                word: "zzz".into(),
                line: 1,
                owner: "workflow `w`".into(),
                suggestion: None,
            }
            .suggestion(),
            None,
        );
        assert_eq!(
            ConfigError::MissingLifecycleOperand {
                step: "afkd_stop",
                line: 1,
                suggestion: None,
            }
            .suggestion(),
            None,
        );

        // A fault that carries no suggestion field at all answers None.
        assert_eq!(ConfigError::UnclosedBlock { line: 7 }.suggestion(), None);
        assert_eq!(ConfigError::StrayComma { line: 2 }.suggestion(), None);
        assert_eq!(ConfigError::MissingSeparator { line: 3 }.suggestion(), None);
    }

    /// The `IncludeCycle` Display joins the include chain with ` -> ` arrows via
    /// [`render_cycle`].
    #[test]
    fn include_cycle_renders_the_chain_with_arrows() {
        let err = ConfigError::IncludeCycle {
            chain: vec![
                PathBuf::from("a.conf"),
                PathBuf::from("b.conf"),
                PathBuf::from("a.conf"),
            ],
        };
        assert_eq!(
            err.to_string(),
            "reference cycle through: a.conf -> b.conf -> a.conf",
        );
    }

    /// A single-element chain renders with no arrow (the join degenerates).
    #[test]
    fn include_cycle_with_one_path_has_no_arrow() {
        let err = ConfigError::IncludeCycle {
            chain: vec![PathBuf::from("solo.conf")],
        };
        assert_eq!(err.to_string(), "reference cycle through: solo.conf");
    }

    /// AC G: the fatal set is **exactly** the six structural/backstop/unreadable
    /// faults; every other variant is recoverable. Table-tested over a representative
    /// of each variant so the split cannot silently drift.
    #[test]
    fn is_fatal_is_true_for_exactly_the_six() {
        let fatal: Vec<ConfigError> = vec![
            ConfigError::ReadMainConfig {
                path: "afkd.conf".into(),
            },
            ConfigError::UnclosedBlock { line: 1 },
            ConfigError::UnexpectedBrace { line: 1 },
            ConfigError::NestingTooDeep { line: 1, limit: 8 },
            ConfigError::IncludeCycle {
                chain: vec!["a.conf".into()],
            },
            ConfigError::IncludeTooDeep {
                path: "a.conf".into(),
                limit: 8,
            },
        ];
        for err in &fatal {
            assert!(err.is_fatal(), "expected fatal: {err:?}");
        }
        let recoverable: Vec<ConfigError> = vec![
            ConfigError::ReadInclude {
                path: "a.conf".into(),
                line: 1,
            },
            ConfigError::UnexpectedTopLevel {
                word: "x".into(),
                line: 1,
            },
            ConfigError::RemovedDirective {
                word: "sparkline_style".into(),
                line: 1,
            },
            ConfigError::UnknownDefinitionKind {
                word: "gadget".into(),
                line: 1,
                suggestion: None,
            },
            ConfigError::UnknownStep {
                word: "frob".into(),
                line: 1,
                owner: "workflow `w`".into(),
                suggestion: None,
            },
            ConfigError::UnknownProperty {
                key: "x".into(),
                line: 1,
                context: "service".into(),
                suggestion: None,
            },
            ConfigError::StrayComma { line: 1 },
            ConfigError::MissingSeparator { line: 1 },
            ConfigError::ServiceWithoutTrigger {
                name: "s".into(),
                line: 1,
            },
            ConfigError::DuplicateBlock {
                keyword: "worker".into(),
                owner: "agent".into(),
                name: "a".into(),
                first_line: 1,
                second_line: 2,
            },
            ConfigError::DuplicateDefinition {
                name: "s".into(),
                first_name: "s".into(),
                first_line: 1,
                second_line: 2,
            },
            ConfigError::UnknownKind {
                role: "worker".into(),
                kind: "claud".into(),
                line: 1,
                suggestion: None,
            },
            ConfigError::WorkerKindAtCallSite { line: 1 },
            ConfigError::UnknownSandbox {
                name: "x".into(),
                line: 1,
                suggestion: None,
            },
            ConfigError::RelativeSandboxPath {
                sandbox: "x".into(),
                key: "read_only".into(),
                path: "usr".into(),
                line: 1,
            },
            ConfigError::RelativeServiceWorkDir {
                service: "s".into(),
                path: "rel".into(),
                line: 1,
            },
            ConfigError::BreakEscapesParallel { line: 1 },
            ConfigError::BadEnvName {
                name: String::new(),
                line: 1,
            },
            ConfigError::DuplicateEnvKey {
                name: "X".into(),
                line: 1,
            },
            ConfigError::InvalidStepProp {
                step: "run_cmd",
                prop: "timeout".into(),
                value: "30x".into(),
                expected: "duration".into(),
                line: 1,
            },
            ConfigError::InvalidServiceProp {
                prop: "autostart",
                value: "maybe".into(),
                line: 1,
            },
            ConfigError::InvalidInstances {
                value: "0".into(),
                line: 1,
            },
            ConfigError::InvalidQueuePriority {
                value: "medium".into(),
                line: 1,
            },
            ConfigError::InvalidIcon {
                value: String::new(),
                fault: IconFault::ZeroWidth,
                line: 1,
            },
            ConfigError::InvalidDescription {
                value: String::new(),
                fault: DescriptionFault::Empty,
                line: 1,
            },
            ConfigError::MutuallyExclusiveProps {
                step: "run_cmd",
                a: "detached",
                b: "timeout",
                line: 1,
            },
            ConfigError::GuardNotCommand {
                lead: GuardLead::Word,
                found: "cmd".into(),
                line: 1,
                suggestion: None,
            },
            ConfigError::GuardBagInCompound { line: 1 },
            ConfigError::UnclosedGuardParen { line: 1 },
            ConfigError::DuplicateRunsDir {
                first_line: 1,
                second_line: 2,
            },
            ConfigError::DuplicateBind {
                first_line: 1,
                second_line: 2,
            },
            ConfigError::DuplicateTop {
                first_line: 1,
                second_line: 2,
            },
            ConfigError::InvalidSetting {
                kind: "claude".into(),
                key: "modl".into(),
                line: 1,
                problem: "unknown".into(),
            },
            ConfigError::MissingRequiredBlock {
                owner: "service".into(),
                name: "s".into(),
                block: "run",
                line: 1,
            },
            ConfigError::EmptySandbox {
                name: "x".into(),
                line: 1,
            },
            ConfigError::DuplicateConst {
                name: "POLL".into(),
                first_name: "POLL".into(),
                first_line: 1,
                second_line: 2,
            },
            ConfigError::UndefinedConst {
                name: "NOPE".into(),
                line: 1,
                suggestion: None,
            },
            ConfigError::ConstCycle {
                names: vec!["A".into(), "B".into()],
                line: 1,
            },
            ConfigError::ConstNotScalar {
                name: "LIST".into(),
                line: 1,
            },
            ConfigError::ConstMissingValue {
                name: "X".into(),
                line: 1,
            },
            ConfigError::MissingLifecycleOperand {
                step: "afkd_restart",
                line: 1,
                suggestion: None,
            },
            ConfigError::UnknownService {
                name: "ghost".into(),
                line: 1,
                suggestion: None,
            },
            ConfigError::SelfStartNotAllowed { line: 1 },
            ConfigError::SelfWaitNotAllowed {
                step: "afkd_stop",
                line: 1,
            },
            ConfigError::TimeoutWithoutWait {
                step: "afkd_stop",
                line: 1,
            },
        ];
        for err in &recoverable {
            assert!(!err.is_fatal(), "expected recoverable: {err:?}");
        }
    }

    /// The five path-located variants report `line() == None`; a line-located one
    /// reports its carried line.
    #[test]
    fn line_is_none_for_the_path_located_variants() {
        assert_eq!(
            ConfigError::ReadMainConfig {
                path: "afkd.conf".into()
            }
            .line(),
            None
        );
        assert_eq!(
            ConfigError::ReadInclude {
                path: "a.conf".into(),
                line: 5
            }
            .line(),
            None
        );
        assert_eq!(
            ConfigError::IncludeCycle {
                chain: vec!["a.conf".into()]
            }
            .line(),
            None
        );
        assert_eq!(
            ConfigError::IncludeTooDeep {
                path: "a.conf".into(),
                limit: 8
            }
            .line(),
            None
        );
        assert_eq!(
            ConfigError::PluginManifest {
                path: "/home/ops/.config/afkd/plugins/linear/afkd-plugin.toml".into(),
                problem: "missing field `exec`".into()
            }
            .line(),
            None
        );
        assert_eq!(ConfigError::UnclosedBlock { line: 14 }.line(), Some(14));
        assert_eq!(
            ConfigError::DuplicateDefinition {
                name: "s".into(),
                first_name: "s".into(),
                first_line: 4,
                second_line: 20
            }
            .line(),
            Some(20)
        );
    }

    /// An unexpected top-level word names the whole legal vocabulary, not the closed
    /// five-spelling set the grammar long ago outgrew: the body states the category and
    /// the fix cell enumerates every definition kind and top-level directive. The
    /// `include` special case (an unquoted target) still wins over both.
    #[test]
    fn an_unexpected_top_level_word_names_the_whole_vocabulary() {
        let fault = |word: &str| ConfigError::UnexpectedTopLevel {
            word: word.into(),
            line: 3,
        };
        let note = fault("gibberish").fix_note();
        // Every definition kind, derived from the grammar's own table.
        for kind in crate::grammar::DEFINITION_KINDS {
            assert!(note.contains(kind), "`{kind}` missing from: {note}");
        }
        // Every top-level directive — `vocab::TOP_LEVEL_DIRECTIVES`, pinned here so a
        // drift in either spelling is a red test rather than a lying error message.
        for directive in [
            "include", "const", "runs_dir", "map", "foreach", "bind", "top", "keys", "plugin",
        ] {
            assert!(
                note.contains(directive),
                "`{directive}` missing from: {note}"
            );
        }
        // The body is category-level: it must not re-enumerate (that is the fix cell's
        // job) and above all must not name a *subset* as if it were the whole set.
        let body = fault("gibberish").card_message();
        assert_eq!(
            body, "Only a definition or a top-level directive may appear here",
            "the body must not enumerate"
        );
        // The `include` arm still wins on both surfaces.
        assert_eq!(
            fault("include").card_message(),
            "`include` target must be quoted"
        );
        assert_eq!(
            fault("include").fix_note(),
            "Use `include \"selfdev.conf\"`"
        );
    }

    #[test]
    fn card_message_and_fix_note_are_pinned() {
        let unknown_step = ConfigError::UnknownStep {
            word: "frobnicate".into(),
            line: 11,
            owner: "workflow `w`".into(),
            suggestion: Some("run_cmd".into()),
        };
        assert_eq!(
            unknown_step.card_message(),
            "Unknown step `frobnicate` in workflow `w`"
        );
        assert_eq!(unknown_step.fix_note(), "Did you mean `run_cmd`?");

        let unquoted_include = ConfigError::UnexpectedTopLevel {
            word: "include".into(),
            line: 14,
        };
        assert_eq!(
            unquoted_include.card_message(),
            "`include` target must be quoted"
        );
        assert_eq!(
            unquoted_include.fix_note(),
            "Use `include \"selfdev.conf\"`"
        );

        let removed = ConfigError::RemovedDirective {
            word: "sparkline_style".into(),
            line: 7,
        };
        assert_eq!(
            removed.card_message(),
            "`sparkline_style` was removed — delete this line"
        );
        assert_eq!(removed.fix_note(), "Remove the line");
        assert_eq!(removed.line(), Some(7));

        let no_trigger = ConfigError::ServiceWithoutTrigger {
            name: "s".into(),
            line: 22,
        };
        assert_eq!(no_trigger.card_message(), "Service `s` has no trigger");
        assert_eq!(no_trigger.fix_note(), "Add a `trigger` block");

        let missing_run = ConfigError::MissingRequiredBlock {
            owner: "service".into(),
            name: "s".into(),
            block: "run",
            line: 3,
        };
        assert_eq!(
            missing_run.card_message(),
            "`service` `s` has no `run` block"
        );
        assert_eq!(missing_run.fix_note(), "Add a `run { … }` block");

        let missing_worker = ConfigError::MissingRequiredBlock {
            owner: "agent".into(),
            name: "a".into(),
            block: "worker",
            line: 3,
        };
        assert_eq!(
            missing_worker.card_message(),
            "`agent` `a` has no `worker` block"
        );
        assert_eq!(
            missing_worker.fix_note(),
            "Add a `worker <kind> { … }` block"
        );

        let empty_sandbox = ConfigError::EmptySandbox {
            name: "x".into(),
            line: 4,
        };
        assert_eq!(empty_sandbox.card_message(), "Sandbox `x` is empty");
        assert_eq!(
            empty_sandbox.fix_note(),
            "An empty sandbox confines nothing new; write `network none` \
             (+ any read_only/read_write) to state the policy"
        );

        // A rejected `description` names the property, echoes the value **as written**
        // (never trimmed, so an all-whitespace one is visibly empty in the card) and reads
        // the fault word, in the `Icon is {word}` shape. The fix note names the cap
        // through the constant, so the number cannot drift out of the hint.
        let description = |value: &str, fault| ConfigError::InvalidDescription {
            value: value.into(),
            fault,
            line: 22,
        };
        let too_long = description("重要 ".repeat(60).trim_end(), DescriptionFault::TooLong);
        assert_eq!(
            too_long.card_message(),
            format!(
                "Description `{}` is too long",
                "重要 ".repeat(60).trim_end()
            )
        );
        assert_eq!(
            too_long.fix_note(),
            format!(
                "Write one sentence: 1–{} characters, no control characters",
                crate::validate::MAX_DESCRIPTION_LEN
            )
        );
        assert_eq!(
            description("mails\tthe digest", DescriptionFault::ControlChar).card_message(),
            "Description `mails\tthe digest` is control character"
        );
        assert_eq!(
            description("   ", DescriptionFault::Empty).card_message(),
            "Description `   ` is empty"
        );
        assert_eq!(too_long.line(), Some(22));

        // A bareword guard names the bareword and lists the guard commands, not
        // the misleading `run_cmd` nudge (a non-command bareword like `frobnicate`).
        let guard_word = ConfigError::GuardNotCommand {
            lead: GuardLead::Word,
            found: "frobnicate".into(),
            line: 32,
            suggestion: None,
        };
        assert_eq!(
            guard_word.card_message(),
            "`frobnicate` is not a guard command"
        );
        assert_eq!(
            guard_word.fix_note(),
            "Guard commands: run_cmd, run_plugin, path_exists, is_file, is_dir, delete_file, \
             delete_dir, create_dir"
        );

        // The removed bare-string form keeps the migration message + fix.
        let guard_str = ConfigError::GuardNotCommand {
            lead: GuardLead::Str,
            found: "\"test -f p\"".into(),
            line: 5,
            suggestion: None,
        };
        assert_eq!(
            guard_str.card_message(),
            "`if` guard must start with a command"
        );
        assert_eq!(guard_str.fix_note(), "Use: if run_cmd \"…\" { }");

        // ADR-0053's two new guard faults: a bag on a compound leaf, and an
        // unclosed grouping paren.
        let bag = ConfigError::GuardBagInCompound { line: 7 };
        assert_eq!(
            bag.to_string(),
            "a guard command inside a boolean expression cannot take a `{ … }` prop bag (line 7)"
        );
        assert_eq!(
            bag.card_message(),
            "No prop bag on a guard inside `&&`/`||`/`not`/parens"
        );
        assert_eq!(
            bag.fix_note(),
            "Give the command its bag as a single-command guard, or move it into the body"
        );

        let paren = ConfigError::UnclosedGuardParen { line: 9 };
        assert_eq!(paren.to_string(), "unclosed `(` in if guard (line 9)");
        assert_eq!(paren.card_message(), "Unclosed `(` in `if` guard");
        assert_eq!(paren.fix_note(), "Add the matching `)`");

        // A suggestion-less unknown step leaves the fix column empty.
        let bare = ConfigError::UnknownStep {
            word: "zzz".into(),
            line: 1,
            owner: "service `s`".into(),
            suggestion: None,
        };
        assert_eq!(bare.fix_note(), "");

        // The lifecycle verbs (ADR-0052). A bare `afkd_restart` leads with the
        // migration pointer; the other verbs get the operand's shape instead.
        let bare_restart = ConfigError::MissingLifecycleOperand {
            step: "afkd_restart",
            line: 2,
            suggestion: Some("afkd_quit".into()),
        };
        assert_eq!(
            bare_restart.card_message(),
            "`afkd_restart` has no service operand"
        );
        assert_eq!(bare_restart.fix_note(), "Did you mean `afkd_quit`?");

        let bare_stop = ConfigError::MissingLifecycleOperand {
            step: "afkd_stop",
            line: 2,
            suggestion: None,
        };
        assert_eq!(
            bare_stop.fix_note(),
            "Write `afkd_stop self` or `afkd_stop <service>`"
        );

        let unknown_service = ConfigError::UnknownService {
            name: "nightlyy".into(),
            line: 9,
            suggestion: Some("nightly".into()),
        };
        assert_eq!(unknown_service.card_message(), "Unknown service `nightlyy`");
        assert_eq!(unknown_service.fix_note(), "Did you mean `nightly`?");

        let self_start = ConfigError::SelfStartNotAllowed { line: 3 };
        assert_eq!(
            self_start.card_message(),
            "`afkd_start self` is meaningless (it is already running)"
        );
        assert_eq!(
            self_start.fix_note(),
            "Drop the step, or name another service"
        );

        let self_wait = ConfigError::SelfWaitNotAllowed {
            step: "afkd_stop",
            line: 3,
        };
        assert_eq!(
            self_wait.card_message(),
            "`afkd_stop self` cannot wait on itself"
        );
        assert_eq!(
            self_wait.fix_note(),
            "Drop `wait`; the wait could only ever observe its own body"
        );

        let orphan_timeout = ConfigError::TimeoutWithoutWait {
            step: "afkd_restart",
            line: 3,
        };
        assert_eq!(
            orphan_timeout.card_message(),
            "`afkd_restart`: `timeout` has no wait to bound"
        );
        assert_eq!(
            orphan_timeout.fix_note(),
            "Drop `timeout`, or wait on another service"
        );

        let malformed = ConfigError::MalformedName {
            name: "a::::c".into(),
            line: 4,
        };
        assert_eq!(
            malformed.card_message(),
            "Malformed name `a::::c`: every `::`-separated segment must be non-empty"
        );
        assert_eq!(
            malformed.fix_note(),
            "Write `a::b::name` — no empty segment"
        );
        assert_eq!(malformed.line(), Some(4));

        let bad_ns_service = ConfigError::UnknownNamespace {
            kind: "service",
            name: "svc".into(),
            namespace: "bar".into(),
            line: 6,
            suggestion: None,
        };
        assert_eq!(
            bad_ns_service.card_message(),
            "Unknown namespace `bar` (no service defines it)"
        );
        assert_eq!(
            bad_ns_service.fix_note(),
            "No service is defined in namespace `bar`"
        );
        assert_eq!(bad_ns_service.line(), Some(6));

        // A sandbox-ref `UnknownNamespace` carries no line of its own, so `line()` pins
        // `Some(0)` — the same line-fallback `UnknownSandbox` uses, deliberate not
        // incidental (a `Finding` renders `file:0` for the reference site).
        let bad_ns_sandbox = ConfigError::UnknownNamespace {
            kind: "sandbox",
            name: "box".into(),
            namespace: "bar".into(),
            line: 0,
            suggestion: None,
        };
        assert_eq!(
            bad_ns_sandbox.card_message(),
            "Unknown namespace `bar` (no sandbox defines it)"
        );
        assert_eq!(bad_ns_sandbox.line(), Some(0));

        // The card-4 shape: once a segment-wise hint is supplied it folds into the
        // base note, mirroring `UnknownDefinitionKind`. (No config emits this yet;
        // pinning the fold now proves the arm.)
        let bad_ns_hinted = ConfigError::UnknownNamespace {
            kind: "service",
            name: "svc".into(),
            namespace: "far".into(),
            line: 6,
            suggestion: Some("foo".into()),
        };
        assert_eq!(
            bad_ns_hinted.fix_note(),
            "Did you mean `foo`? (No service is defined in namespace `far`)"
        );

        // The unpressable ctrl chord. All four surfaces are pinned because the fix note
        // is the whole point of the fault: it has to hand the author the lowercase
        // spelling, derived from the atom rather than restated.
        let ctrl_upper = ConfigError::KeyCtrlUppercase {
            chord: "ctrl-Q".into(),
            line: 12,
        };
        assert_eq!(
            ctrl_upper.to_string(),
            "ctrl chord `ctrl-Q` must spell its key lowercase (line 12)"
        );
        assert_eq!(
            ctrl_upper.card_message(),
            "Ctrl chord `ctrl-Q` must spell its key lowercase"
        );
        assert_eq!(
            ctrl_upper.fix_note(),
            "Write `ctrl-q` — the terminal cannot distinguish Ctrl+Shift"
        );
        assert_eq!(ctrl_upper.line(), Some(12));
    }

    /// `DuplicateBlock` now rides every repeated single-instance core property, so
    /// its wording has to read for a **scalar** (`work_dir "/srv/媒体"`) as well as
    /// for a **block** (`worker`) — the old "has two `work_dir` blocks" did not.
    /// Both shapes are pinned here, `Display` and card body alike.
    #[test]
    fn duplicate_property_words_a_scalar_and_a_block_alike() {
        let scalar = ConfigError::DuplicateBlock {
            keyword: "work_dir".into(),
            owner: "service".into(),
            name: "媒体-ingest".into(),
            first_line: 3,
            second_line: 4,
        };
        assert_eq!(
            scalar.to_string(),
            "duplicate `work_dir` in service `媒体-ingest`: first at line 3, repeated at line 4"
        );
        assert_eq!(
            scalar.card_message(),
            "`service` `媒体-ingest` sets `work_dir` twice (first line 3, repeat line 4)"
        );
        assert_eq!(scalar.fix_note(), "Keep one");
        assert_eq!(scalar.line(), Some(4));

        let block = ConfigError::DuplicateBlock {
            keyword: "worker".into(),
            owner: "agent".into(),
            name: "媒体-tagger".into(),
            first_line: 12,
            second_line: 19,
        };
        assert_eq!(
            block.to_string(),
            "duplicate `worker` in agent `媒体-tagger`: first at line 12, repeated at line 19"
        );
        assert_eq!(
            block.card_message(),
            "`agent` `媒体-tagger` sets `worker` twice (first line 12, repeat line 19)"
        );
        assert_eq!(block.fix_note(), "Keep one");
        assert_eq!(block.line(), Some(19));
    }

    /// `InvalidStepProp`'s fix branches on the expected value kind so it never
    /// hands a duration hint for a boolean prop (or vice versa) — the "technically
    /// adjacent but misleading" smell the audit swept.
    #[test]
    fn invalid_step_prop_fix_note_matches_the_expected_kind() {
        let duration = ConfigError::InvalidStepProp {
            step: "run_cmd",
            prop: "timeout".into(),
            value: "30x".into(),
            expected: "duration".into(),
            line: 7,
        };
        assert_eq!(duration.fix_note(), "Use e.g. 30s, 5m, 2h");

        let boolean = ConfigError::InvalidStepProp {
            step: "run_cmd",
            prop: "detached".into(),
            value: "xyz".into(),
            expected: "boolean".into(),
            line: 7,
        };
        assert_eq!(boolean.fix_note(), "Use yes/no/true/false");
    }

    /// The three duplicate-name faults each word **two** ways, and the fold is what
    /// decides which: two occurrences that spelled the name alike keep today's "defined
    /// twice" text byte-for-byte, while two spellings of one name say so and offer the
    /// spelling fix instead. Asserted over a non-ASCII pair (`MÜNCHEN`/`münchen`), the
    /// case an ASCII-only fold would never produce.
    #[test]
    fn a_duplicate_words_a_case_collision_differently_from_a_repeat() {
        let same = [
            ConfigError::DuplicateDefinition {
                name: "münchen::部署".into(),
                first_name: "münchen::部署".into(),
                first_line: 3,
                second_line: 40,
            },
            ConfigError::DuplicateConst {
                name: "münchen::PROMPTS".into(),
                first_name: "münchen::PROMPTS".into(),
                first_line: 3,
                second_line: 40,
            },
            ConfigError::DuplicateMap {
                name: "münchen::repos".into(),
                first_name: "münchen::repos".into(),
                first_line: 3,
                second_line: 40,
            },
        ];
        let messages: Vec<String> = same.iter().map(ConfigError::card_message).collect();
        assert_eq!(
            messages,
            [
                "`münchen::部署` defined twice (lines 3 and 40)",
                "Const `münchen::PROMPTS` defined twice (lines 3 and 40)",
                "Map `münchen::repos` defined twice (lines 3 and 40)",
            ]
        );
        for error in &same {
            assert_eq!(error.fix_note(), "Rename or remove one", "{error}");
            // The Display one-liner carries no parenthetical when the spellings match.
            assert!(!error.to_string().contains("first spelled"), "{error}");
        }

        let differing = [
            ConfigError::DuplicateDefinition {
                name: "MÜNCHEN::部署".into(),
                first_name: "münchen::部署".into(),
                first_line: 3,
                second_line: 40,
            },
            ConfigError::DuplicateConst {
                name: "MÜNCHEN::PROMPTS".into(),
                first_name: "münchen::PROMPTS".into(),
                first_line: 3,
                second_line: 40,
            },
            ConfigError::DuplicateMap {
                name: "MÜNCHEN::repos".into(),
                first_name: "münchen::repos".into(),
                first_line: 3,
                second_line: 40,
            },
        ];
        let messages: Vec<String> = differing.iter().map(ConfigError::card_message).collect();
        assert_eq!(
            messages,
            [
                "`münchen::部署` and `MÜNCHEN::部署` are the same name (lines 3 and 40)",
                "Consts `münchen::PROMPTS` and `MÜNCHEN::PROMPTS` are the same name (lines 3 and 40)",
                "Maps `münchen::repos` and `MÜNCHEN::repos` are the same name (lines 3 and 40)",
            ]
        );
        for error in &differing {
            assert_eq!(
                error.fix_note(),
                "Pick one spelling; names ignore case",
                "{error}"
            );
            // …and the run-path banner names the kept spelling too.
            assert!(
                error.to_string().contains("(first spelled `münchen::"),
                "{error}"
            );
        }
    }

    /// A namespace spelled two ways renders the same way the duplicates do — both
    /// spellings, both lines, and the one spelling fix.
    #[test]
    fn a_namespace_case_conflict_names_both_spellings_and_both_lines() {
        let err = ConfigError::NamespaceCaseConflict {
            namespace: "Afkd".into(),
            first: "afkd".into(),
            first_line: 3,
            line: 40,
        };
        assert_eq!(
            err.card_message(),
            "`Afkd` and `afkd` are the same namespace: first at line 3, again at line 40"
        );
        assert_eq!(err.fix_note(), "Pick one spelling; names ignore case");
        // Located at the *later* definition, the one the operator edits.
        assert_eq!(err.line(), Some(40));
        assert!(!err.is_fatal());
        assert_eq!(
            err.to_string(),
            "namespace `Afkd` is also spelled `afkd`: first at line 3, again at line 40"
        );
    }

    /// The const faults (ADR-0051) render their card message, `→ fix`, suggestion, and
    /// line consistently with the rest of the catalogue.
    #[test]
    fn const_faults_are_pinned() {
        let dup = ConfigError::DuplicateConst {
            name: "POLL".into(),
            first_name: "POLL".into(),
            first_line: 3,
            second_line: 7,
        };
        assert_eq!(
            dup.card_message(),
            "Const `POLL` defined twice (lines 3 and 7)"
        );
        assert_eq!(dup.fix_note(), "Rename or remove one");
        assert_eq!(dup.line(), Some(7)); // the repeat's line

        let undef = ConfigError::UndefinedConst {
            name: "POLI".into(),
            line: 5,
            suggestion: Some("POLL".into()),
        };
        assert_eq!(undef.card_message(), "Undefined const `POLI`");
        assert_eq!(undef.suggestion(), Some("POLL"));
        assert_eq!(undef.fix_note(), "Did you mean `POLL`?");
        assert_eq!(undef.line(), Some(5));

        // A suggestion-less undefined leaves the fix column empty.
        let undef_bare = ConfigError::UndefinedConst {
            name: "ZZZZZ".into(),
            line: 5,
            suggestion: None,
        };
        assert_eq!(undef_bare.suggestion(), None);
        assert_eq!(undef_bare.fix_note(), "");

        // The three run-injected `AFKD_*` names carry the migration hint on the fix
        // column (pointing a config value at `@{run:scratch_dir}`), while the `problem`
        // line stays the ordinary "not set" and every other name keeps the `sops` fix.
        let scratch = ConfigError::UndefinedEnv {
            name: "AFKD_SCRATCH_DIR".into(),
            line: 3,
        };
        assert_eq!(
            scratch.card_message(),
            "Environment variable `AFKD_SCRATCH_DIR` is not set"
        );
        assert!(
            scratch.fix_note().contains("@{run:scratch_dir}"),
            "{}",
            scratch.fix_note()
        );
        // The instance vars have no config-value spelling, so their fix redirects to the
        // body form instead of `@{run:…}` — a third wording, not a copy of scratch's.
        let instance = ConfigError::UndefinedEnv {
            name: "AFKD_INSTANCE".into(),
            line: 3,
        };
        assert_eq!(
            instance.fix_note(),
            "Set by afkd per run; use `$AFKD_INSTANCE` in a run_cmd/prompt body \
             (it has no config-value spelling)"
        );
        let ordinary = ConfigError::UndefinedEnv {
            name: "BOARD_TOKEN".into(),
            line: 3,
        };
        assert_eq!(
            ordinary.fix_note(),
            "Export `BOARD_TOKEN`, or run afkd under e.g. `sops exec-env`"
        );

        // An `IllegalRunRef` names the legal set with a did-you-mean; the empty-set
        // position reads "no `@{run:…}` reference is legal here".
        let illegal = ConfigError::IllegalRunRef {
            key: "scratch_dirr".into(),
            legal: vec!["scratch_dir".into(), "name".into()],
            line: 4,
            suggestion: Some("scratch_dir".into()),
        };
        assert_eq!(
            illegal.card_message(),
            "`@{run:scratch_dirr}` is not a valid run reference here"
        );
        assert_eq!(
            illegal.fix_note(),
            "Did you mean `scratch_dir`? Valid: scratch_dir, name"
        );
        let none_legal = ConfigError::IllegalRunRef {
            key: "cost".into(),
            legal: vec![],
            line: 4,
            suggestion: None,
        };
        assert_eq!(
            none_legal.fix_note(),
            "No `@{run:…}` reference is legal here"
        );

        let cycle = ConfigError::ConstCycle {
            names: vec!["A".into(), "B".into()],
            line: 2,
        };
        assert_eq!(cycle.card_message(), "Const cycle: A -> B");
        assert_eq!(cycle.to_string(), "const reference cycle through: A -> B");
        assert_eq!(cycle.fix_note(), "Break the loop");
        assert_eq!(cycle.line(), Some(2));

        let not_scalar = ConfigError::ConstNotScalar {
            name: "LIST".into(),
            line: 9,
        };
        assert_eq!(
            not_scalar.card_message(),
            "Const `LIST` is a list, not a single value"
        );
        assert_eq!(
            not_scalar.fix_note(),
            "Splice a list with a bare `@NAME` in a list position"
        );
        assert_eq!(not_scalar.line(), Some(9));

        let missing = ConfigError::ConstMissingValue {
            name: "X".into(),
            line: 4,
        };
        assert_eq!(missing.card_message(), "Const `X` has no value");
        assert_eq!(missing.fix_note(), "Give it a value: `const NAME value`");
        assert_eq!(missing.line(), Some(4));

        let before = ConfigError::ConstReferencedBeforeDeclared {
            name: "FOO".into(),
            line: 6,
        };
        assert_eq!(
            before.to_string(),
            "const `FOO` is used before it is declared (line 6)"
        );
        assert_eq!(
            before.card_message(),
            "Const `FOO` used before it is declared"
        );
        assert_eq!(before.fix_note(), "Move the `const` above its use");
        assert_eq!(before.line(), Some(6));
    }

    /// The card message drops the `(line N)` the `Display` one-liner carries — the
    /// line lives in the card's `file:line` column, and `Display` stays intact.
    #[test]
    fn card_message_omits_the_line_that_display_carries() {
        let err = ConfigError::StrayComma { line: 9 };
        assert!(err.to_string().contains("line 9"));
        assert!(!err.card_message().contains("line 9"));
        assert_eq!(err.card_message(), "Commas are not used here");
    }

    // --- the whole catalogue, walked -------------------------------------------

    /// The variant name of a fault, as the specimen-coverage check's identity.
    ///
    /// The match is **exhaustive on purpose**: a new [`ConfigError`] variant fails to
    /// compile here, and its author then adds an arm **and** a specimen to
    /// [`specimens`] below (the count assert alone cannot catch a missing specimen,
    /// only a removed one).
    fn tag(error: &ConfigError) -> &'static str {
        match error {
            ConfigError::ReadMainConfig { .. } => "ReadMainConfig",
            ConfigError::ReadInclude { .. } => "ReadInclude",
            ConfigError::PluginManifest { .. } => "PluginManifest",
            ConfigError::IncludeGlobInDirectory { .. } => "IncludeGlobInDirectory",
            ConfigError::UnclosedBlock { .. } => "UnclosedBlock",
            ConfigError::UnexpectedBrace { .. } => "UnexpectedBrace",
            ConfigError::UnexpectedTopLevel { .. } => "UnexpectedTopLevel",
            ConfigError::RemovedDirective { .. } => "RemovedDirective",
            ConfigError::UnknownDefinitionKind { .. } => "UnknownDefinitionKind",
            ConfigError::UnknownStep { .. } => "UnknownStep",
            ConfigError::UnknownProperty { .. } => "UnknownProperty",
            ConfigError::StrayComma { .. } => "StrayComma",
            ConfigError::MissingSeparator { .. } => "MissingSeparator",
            ConfigError::NestingTooDeep { .. } => "NestingTooDeep",
            ConfigError::ServiceWithoutTrigger { .. } => "ServiceWithoutTrigger",
            ConfigError::IncludeCycle { .. } => "IncludeCycle",
            ConfigError::IncludeTooDeep { .. } => "IncludeTooDeep",
            ConfigError::DuplicateBlock { .. } => "DuplicateBlock",
            ConfigError::DuplicateDefinition { .. } => "DuplicateDefinition",
            ConfigError::UnknownKind { .. } => "UnknownKind",
            ConfigError::UnknownPlugin { .. } => "UnknownPlugin",
            ConfigError::PluginNotCompanion { .. } => "PluginNotCompanion",
            ConfigError::UnknownPluginCommand { .. } => "UnknownPluginCommand",
            ConfigError::NotACommandProvider { .. } => "NotACommandProvider",
            ConfigError::WorkerKindAtCallSite { .. } => "WorkerKindAtCallSite",
            ConfigError::UnknownWorkflow { .. } => "UnknownWorkflow",
            ConfigError::UnknownAgent { .. } => "UnknownAgent",
            ConfigError::UnknownSandbox { .. } => "UnknownSandbox",
            ConfigError::UnknownQueue { .. } => "UnknownQueue",
            ConfigError::RelativeSandboxPath { .. } => "RelativeSandboxPath",
            ConfigError::RelativeServiceWorkDir { .. } => "RelativeServiceWorkDir",
            ConfigError::BreakEscapesParallel { .. } => "BreakEscapesParallel",
            ConfigError::BadEnvName { .. } => "BadEnvName",
            ConfigError::DuplicateEnvKey { .. } => "DuplicateEnvKey",
            ConfigError::InvalidStepProp { .. } => "InvalidStepProp",
            ConfigError::InvalidServiceProp { .. } => "InvalidServiceProp",
            ConfigError::InvalidInstances { .. } => "InvalidInstances",
            ConfigError::InvalidQueuePriority { .. } => "InvalidQueuePriority",
            ConfigError::InvalidQueueParallelism { .. } => "InvalidQueueParallelism",
            ConfigError::ReservedInstanceName { .. } => "ReservedInstanceName",
            ConfigError::InvalidIcon { .. } => "InvalidIcon",
            ConfigError::InvalidDescription { .. } => "InvalidDescription",
            ConfigError::MutuallyExclusiveProps { .. } => "MutuallyExclusiveProps",
            ConfigError::GuardNotCommand { .. } => "GuardNotCommand",
            ConfigError::GuardBagInCompound { .. } => "GuardBagInCompound",
            ConfigError::UnclosedGuardParen { .. } => "UnclosedGuardParen",
            ConfigError::DuplicateRunsDir { .. } => "DuplicateRunsDir",
            ConfigError::DuplicateBind { .. } => "DuplicateBind",
            ConfigError::DuplicateTop { .. } => "DuplicateTop",
            ConfigError::InvalidSetting { .. } => "InvalidSetting",
            ConfigError::MissingRequiredBlock { .. } => "MissingRequiredBlock",
            ConfigError::EmptySandbox { .. } => "EmptySandbox",
            ConfigError::DuplicateConst { .. } => "DuplicateConst",
            ConfigError::UndefinedConst { .. } => "UndefinedConst",
            ConfigError::UndefinedEnv { .. } => "UndefinedEnv",
            ConfigError::IllegalRunRef { .. } => "IllegalRunRef",
            ConfigError::ConstCycle { .. } => "ConstCycle",
            ConfigError::ConstNotScalar { .. } => "ConstNotScalar",
            ConfigError::ConstReferencedBeforeDeclared { .. } => "ConstReferencedBeforeDeclared",
            ConfigError::ConstMissingValue { .. } => "ConstMissingValue",
            ConfigError::MalformedName { .. } => "MalformedName",
            ConfigError::MapEmpty { .. } => "MapEmpty",
            ConfigError::MapEntryMissingValue { .. } => "MapEntryMissingValue",
            ConfigError::DuplicateMapKey { .. } => "DuplicateMapKey",
            ConfigError::DuplicateMap { .. } => "DuplicateMap",
            ConfigError::NamespaceCaseConflict { .. } => "NamespaceCaseConflict",
            ConfigError::UndefinedForeachMap { .. } => "UndefinedForeachMap",
            ConfigError::UndefinedMapKey { .. } => "UndefinedMapKey",
            ConfigError::ForeachArityMismatch { .. } => "ForeachArityMismatch",
            ConfigError::LoopVarShadowsConst { .. } => "LoopVarShadowsConst",
            ConfigError::MapUsedBeforeDeclared { .. } => "MapUsedBeforeDeclared",
            ConfigError::ForeachBodyNotDefinition { .. } => "ForeachBodyNotDefinition",
            ConfigError::ForEachMissingIn { .. } => "ForEachMissingIn",
            ConfigError::BreakBindsForeach { .. } => "BreakBindsForeach",
            ConfigError::ForeachNested { .. } => "ForeachNested",
            ConfigError::MissingLifecycleOperand { .. } => "MissingLifecycleOperand",
            ConfigError::UnknownService { .. } => "UnknownService",
            ConfigError::UnknownNamespace { .. } => "UnknownNamespace",
            ConfigError::SelfStartNotAllowed { .. } => "SelfStartNotAllowed",
            ConfigError::SelfWaitNotAllowed { .. } => "SelfWaitNotAllowed",
            ConfigError::TimeoutWithoutWait { .. } => "TimeoutWithoutWait",
            ConfigError::KeyUnknownScope { .. } => "KeyUnknownScope",
            ConfigError::KeyUnknownAction { .. } => "KeyUnknownAction",
            ConfigError::KeyUnknownToken { .. } => "KeyUnknownToken",
            ConfigError::KeySequenceUnsupported { .. } => "KeySequenceUnsupported",
            ConfigError::KeyCtrlUppercase { .. } => "KeyCtrlUppercase",
            ConfigError::KeyCollision { .. } => "KeyCollision",
            ConfigError::Lang { .. } => "Lang",
        }
    }

    /// The number of [`ConfigError`] variants [`specimens`] must witness.
    const VARIANT_COUNT: usize = 88;

    /// The five **path-located** variants: [`ConfigError::line`] answers `None` and a
    /// [`Finding`](crate::Finding) renders their location as the bare path.
    const PATH_LOCATED: [&str; 5] = [
        "ReadMainConfig",
        "ReadInclude",
        "IncludeCycle",
        "IncludeTooDeep",
        "PluginManifest",
    ];

    /// One specimen per [`ConfigError`] variant, plus a second (or third) wherever an
    /// arm **branches internally** and words each branch differently: the `include`
    /// half of `UnexpectedTopLevel`, each [`IconFault`], [`DescriptionFault`] and
    /// [`GuardLead`],
    /// `InvalidStepProp`'s duration/boolean/other kinds, `MissingRequiredBlock`'s
    /// `worker` special case, and every suggestion-carrying variant both with and
    /// without a candidate.
    ///
    /// The data is realistic rather than `foo`/`bar` — a nested include path, a
    /// non-ASCII service name, values carrying spaces — so a wording that mangles its
    /// operand shows up in the assertions below.
    fn specimens() -> Vec<ConfigError> {
        let conf = || PathBuf::from("conf.d/services/媒体-ingest.conf");
        vec![
            ConfigError::ReadMainConfig {
                path: "/home/ops/.config/afkd/afkd.conf".into(),
            },
            ConfigError::PluginManifest {
                path: "/home/ops/.config/afkd/plugins/媒体-linear/afkd-plugin.toml".into(),
                problem: "declares plugin protocol 2; this afkd speaks 1".into(),
            },
            ConfigError::ReadInclude {
                path: conf(),
                line: 12,
            },
            ConfigError::IncludeGlobInDirectory {
                pattern: "conf.*/媒体-*.conf".into(),
                line: 12,
            },
            ConfigError::UnclosedBlock { line: 12 },
            ConfigError::UnexpectedBrace { line: 12 },
            ConfigError::UnexpectedTopLevel {
                word: "include".into(),
                line: 3,
            },
            ConfigError::UnexpectedTopLevel {
                word: "媒体".into(),
                line: 3,
            },
            ConfigError::RemovedDirective {
                word: "worktree".into(),
                line: 4,
            },
            ConfigError::UnknownDefinitionKind {
                word: "servce".into(),
                line: 5,
                suggestion: Some("service".into()),
            },
            ConfigError::UnknownDefinitionKind {
                word: "媒体".into(),
                line: 5,
                suggestion: None,
            },
            ConfigError::UnknownStep {
                word: "run_agnet".into(),
                line: 6,
                owner: "service `媒体-ingest`".into(),
                suggestion: Some("run_agent".into()),
            },
            ConfigError::UnknownStep {
                word: "媒体".into(),
                line: 6,
                owner: "workflow `nightly deploy`".into(),
                suggestion: None,
            },
            ConfigError::UnknownProperty {
                key: "timeut".into(),
                line: 7,
                context: "run_cmd".into(),
                suggestion: Some("timeout".into()),
            },
            ConfigError::UnknownProperty {
                key: "媒体".into(),
                line: 7,
                context: "service".into(),
                suggestion: None,
            },
            ConfigError::StrayComma { line: 8 },
            ConfigError::MissingSeparator { line: 8 },
            ConfigError::NestingTooDeep { line: 9, limit: 8 },
            ConfigError::ServiceWithoutTrigger {
                name: "媒体-ingest".into(),
                line: 10,
            },
            ConfigError::IncludeCycle {
                chain: vec![conf(), "conf.d/shared.conf".into(), conf()],
            },
            ConfigError::IncludeTooDeep {
                path: conf(),
                limit: 8,
            },
            ConfigError::DuplicateBlock {
                keyword: "trigger".into(),
                owner: "service".into(),
                name: "媒体-ingest".into(),
                first_line: 11,
                second_line: 19,
            },
            ConfigError::DuplicateDefinition {
                name: "媒体-ingest".into(),
                first_name: "媒体-ingest".into(),
                first_line: 11,
                second_line: 19,
            },
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "intreval".into(),
                line: 12,
                suggestion: Some("interval".into()),
            },
            // Both suggestion branches of the plugin block's unknown-name fault, and a
            // scoped name — the shape a scoped name has — so a wording
            // that shears `@`/`/` off the operand shows up here.
            ConfigError::UnknownPlugin {
                name: "@testplugs/媒体-webui".into(),
                line: 21,
                suggestion: Some("@testplugs/媒体-webgui".into()),
            },
            ConfigError::UnknownPlugin {
                name: "媒体".into(),
                line: 21,
                suggestion: None,
            },
            // Both shapes a `plugin` block may not name, each worded to where its
            // settings actually go.
            ConfigError::PluginNotCompanion {
                name: "媒体-linear".into(),
                shape: "provider".into(),
                line: 21,
            },
            ConfigError::PluginNotCompanion {
                name: "媒体-house-style".into(),
                shape: "conf-pack".into(),
                line: 21,
            },
            // Both suggestion branches of the `run_plugin` unknown-verb fault, over a
            // scoped plugin name, so a wording that shears `@`/`/` off either operand
            // shows up here.
            ConfigError::UnknownPluginCommand {
                plugin: "@testplugs/媒体-linear".into(),
                verb: "commnt".into(),
                line: 21,
                suggestion: Some("comment".into()),
            },
            ConfigError::UnknownPluginCommand {
                plugin: "媒体-linear".into(),
                verb: "媒体".into(),
                line: 21,
                suggestion: None,
            },
            // Both shapes a `run_plugin` step may not name, each worded to what that
            // shape is reached by instead.
            ConfigError::NotACommandProvider {
                name: "媒体-webui".into(),
                shape: "companion".into(),
                line: 21,
            },
            ConfigError::NotACommandProvider {
                name: "媒体-house-style".into(),
                shape: "conf-pack".into(),
                line: 21,
            },
            ConfigError::UnknownKind {
                role: "worker".into(),
                kind: "媒体".into(),
                line: 12,
                suggestion: None,
            },
            ConfigError::WorkerKindAtCallSite { line: 13 },
            ConfigError::UnknownWorkflow {
                name: "nightly-depoly".into(),
                line: 0,
                suggestion: Some("nightly-deploy".into()),
            },
            ConfigError::UnknownWorkflow {
                name: "媒体::取り込み".into(),
                line: 0,
                suggestion: None,
            },
            ConfigError::UnknownAgent {
                name: "codr".into(),
                line: 0,
                suggestion: Some("coder".into()),
            },
            ConfigError::UnknownAgent {
                name: "媒体::編集者".into(),
                line: 0,
                suggestion: None,
            },
            ConfigError::UnknownSandbox {
                name: "lockd".into(),
                line: 14,
                suggestion: Some("locked".into()),
            },
            ConfigError::UnknownSandbox {
                name: "媒体".into(),
                line: 14,
                suggestion: None,
            },
            ConfigError::UnknownQueue {
                name: "heavey".into(),
                line: 14,
                suggestion: Some("heavy".into()),
            },
            ConfigError::UnknownQueue {
                name: "媒体-lane".into(),
                line: 14,
                suggestion: None,
            },
            ConfigError::RelativeSandboxPath {
                sandbox: "locked".into(),
                key: "read_only".into(),
                path: "../shared media".into(),
                line: 15,
            },
            ConfigError::RelativeServiceWorkDir {
                service: "媒体-ingest".into(),
                path: "./work dir".into(),
                line: 16,
            },
            ConfigError::BreakEscapesParallel { line: 17 },
            ConfigError::BadEnvName {
                name: "MEDIA ROOT".into(),
                line: 18,
            },
            // The empty-name branch: `env { = "v" }` words itself differently.
            ConfigError::BadEnvName {
                name: String::new(),
                line: 18,
            },
            ConfigError::DuplicateEnvKey {
                name: "MEDIA_ROOT".into(),
                line: 18,
            },
            ConfigError::InvalidStepProp {
                step: "run_cmd",
                prop: "timeout".into(),
                value: "30 x".into(),
                expected: "duration".into(),
                line: 19,
            },
            ConfigError::InvalidStepProp {
                step: "run_cmd",
                prop: "detached".into(),
                value: "媒体".into(),
                expected: "boolean".into(),
                line: 19,
            },
            ConfigError::InvalidStepProp {
                step: "delete_dir",
                prop: "recurse".into(),
                value: "媒体".into(),
                expected: "flag".into(),
                line: 19,
            },
            ConfigError::InvalidServiceProp {
                prop: "autostart",
                value: "maybe not".into(),
                line: 20,
            },
            ConfigError::InvalidInstances {
                value: "many".into(),
                line: 21,
            },
            // Both branches of the level fault: a word that is not a level, and the
            // empty value a bare `priority` leaves behind.
            ConfigError::InvalidQueuePriority {
                value: "medium".into(),
                line: 21,
            },
            // Both branches of the width fault too: the out-of-range number `validate`
            // raises, and the empty value a bare `parallelism` leaves the grammar.
            ConfigError::InvalidQueueParallelism {
                name: "媒体-lane".into(),
                value: "33".into(),
                line: 21,
            },
            ConfigError::InvalidQueueParallelism {
                name: "媒体-lane".into(),
                value: String::new(),
                line: 21,
            },
            ConfigError::ReservedInstanceName {
                name: "媒体-ingest.2".into(),
                base: "ops::媒体-ingest".into(),
                base_line: 11,
                line: 21,
            },
            ConfigError::InvalidIcon {
                value: "a\tb".into(),
                fault: IconFault::ControlChar,
                line: 22,
            },
            ConfigError::InvalidIcon {
                value: String::new(),
                fault: IconFault::ZeroWidth,
                line: 22,
            },
            ConfigError::InvalidIcon {
                value: "媒体📝".into(),
                fault: IconFault::TooWide,
                line: 22,
            },
            ConfigError::InvalidDescription {
                value: "mails the digest\tto ops".into(),
                fault: DescriptionFault::ControlChar,
                line: 22,
            },
            ConfigError::InvalidDescription {
                value: "   ".into(),
                fault: DescriptionFault::Empty,
                line: 22,
            },
            ConfigError::InvalidDescription {
                value: "媒体 ✓ ".repeat(40),
                fault: DescriptionFault::TooLong,
                line: 22,
            },
            ConfigError::MutuallyExclusiveProps {
                step: "run_cmd",
                a: "timeout",
                b: "detached",
                line: 23,
            },
            ConfigError::GuardNotCommand {
                lead: GuardLead::Word,
                found: "is_fil".into(),
                line: 24,
                suggestion: Some("is_file".into()),
            },
            ConfigError::GuardNotCommand {
                lead: GuardLead::Word,
                found: "媒体".into(),
                line: 24,
                suggestion: None,
            },
            ConfigError::GuardNotCommand {
                lead: GuardLead::Str,
                found: "\"test -f p\"".into(),
                line: 24,
                suggestion: None,
            },
            ConfigError::GuardNotCommand {
                lead: GuardLead::Other,
                found: "end of input".into(),
                line: 24,
                suggestion: None,
            },
            ConfigError::GuardBagInCompound { line: 25 },
            ConfigError::UnclosedGuardParen { line: 25 },
            ConfigError::DuplicateRunsDir {
                first_line: 1,
                second_line: 26,
            },
            ConfigError::DuplicateBind {
                first_line: 1,
                second_line: 26,
            },
            ConfigError::DuplicateTop {
                first_line: 1,
                second_line: 26,
            },
            ConfigError::InvalidSetting {
                kind: "interval".into(),
                key: "every".into(),
                line: 27,
                problem: "`1 hour` is not a duration; did you mean `1h`?".into(),
            },
            ConfigError::MissingRequiredBlock {
                owner: "agent".into(),
                name: "媒体-bot".into(),
                block: "worker",
                line: 28,
            },
            ConfigError::MissingRequiredBlock {
                owner: "service".into(),
                name: "媒体-ingest".into(),
                block: "run",
                line: 28,
            },
            ConfigError::EmptySandbox {
                name: "locked".into(),
                line: 29,
            },
            ConfigError::DuplicateConst {
                name: "POLL_INTERVAL".into(),
                first_name: "POLL_INTERVAL".into(),
                first_line: 2,
                second_line: 30,
            },
            ConfigError::UndefinedConst {
                name: "POLL_INTERVAI".into(),
                line: 31,
                suggestion: Some("POLL_INTERVAL".into()),
            },
            ConfigError::UndefinedConst {
                name: "媒体".into(),
                line: 31,
                suggestion: None,
            },
            ConfigError::UndefinedEnv {
                name: "MEDIA_ROOT".into(),
                line: 32,
            },
            // The scratch-dir migration branch, worded apart from the plain unset one.
            ConfigError::UndefinedEnv {
                name: "AFKD_SCRATCH_DIR".into(),
                line: 32,
            },
            // The instance-var branch: a third wording again, since those names have no
            // config-value spelling at all.
            ConfigError::UndefinedEnv {
                name: "AFKD_INSTANCE".into(),
                line: 32,
            },
            // A late-bind position: a typo of a legal context key, with a candidate.
            ConfigError::IllegalRunRef {
                key: "scratch_dirr".into(),
                legal: vec!["scratch_dir".into(), "name".into()],
                line: 32,
                suggestion: Some("scratch_dir".into()),
            },
            // An empty-set position (a `runs_dir`/trigger value): no key is legal here.
            ConfigError::IllegalRunRef {
                key: "cost".into(),
                legal: vec![],
                line: 33,
                suggestion: None,
            },
            ConfigError::ConstCycle {
                names: vec![
                    "POLL_INTERVAL".into(),
                    "BASE".into(),
                    "POLL_INTERVAL".into(),
                ],
                line: 33,
            },
            ConfigError::ConstNotScalar {
                name: "SKILL_LIST".into(),
                line: 34,
            },
            ConfigError::ConstReferencedBeforeDeclared {
                name: "POLL_INTERVAL".into(),
                line: 35,
            },
            ConfigError::ConstMissingValue {
                name: "POLL_INTERVAL".into(),
                line: 36,
            },
            ConfigError::MalformedName {
                name: "ops::".into(),
                line: 37,
            },
            ConfigError::MapEmpty {
                name: "repos".into(),
                line: 38,
            },
            ConfigError::MapEntryMissingValue {
                map: "repos".into(),
                key: "媒体".into(),
                line: 39,
            },
            ConfigError::DuplicateMapKey {
                map: "repos".into(),
                key: "媒体".into(),
                first_line: 39,
                second_line: 41,
            },
            ConfigError::DuplicateMap {
                name: "repos".into(),
                first_name: "repos".into(),
                first_line: 38,
                second_line: 44,
            },
            // The case-collision branch of each duplicate fault: a second spelling of
            // one name, which words differently from "defined twice" and offers a
            // different fix. Walked by the catalogue and prose tests like any other.
            ConfigError::DuplicateMap {
                name: "媒体::Repos".into(),
                first_name: "媒体::repos".into(),
                first_line: 38,
                second_line: 44,
            },
            ConfigError::DuplicateDefinition {
                name: "媒体::Ingest".into(),
                first_name: "媒体::ingest".into(),
                first_line: 11,
                second_line: 19,
            },
            ConfigError::DuplicateConst {
                name: "媒体::poll_interval".into(),
                first_name: "媒体::POLL_INTERVAL".into(),
                first_line: 2,
                second_line: 30,
            },
            ConfigError::NamespaceCaseConflict {
                namespace: "媒体".into(),
                first: "媒體".into(),
                first_line: 3,
                line: 40,
            },
            ConfigError::UndefinedForeachMap {
                name: "repo".into(),
                line: 45,
                suggestion: Some("repos".into()),
            },
            ConfigError::UndefinedForeachMap {
                name: "媒体".into(),
                line: 45,
                suggestion: None,
            },
            ConfigError::UndefinedMapKey {
                map: "repos".into(),
                key: "blg".into(),
                line: 46,
                suggestion: Some("blog".into()),
            },
            ConfigError::UndefinedMapKey {
                map: "repos".into(),
                key: "媒体".into(),
                line: 46,
                suggestion: None,
            },
            ConfigError::ForeachArityMismatch {
                map: "repos".into(),
                key: "媒体".into(),
                expected: 3,
                found: 2,
                line: 47,
            },
            ConfigError::LoopVarShadowsConst {
                var: "POLL_INTERVAL".into(),
                line: 48,
            },
            ConfigError::MapUsedBeforeDeclared {
                name: "repos".into(),
                line: 49,
            },
            ConfigError::ForeachBodyNotDefinition { line: 50 },
            ConfigError::ForEachMissingIn { line: 50 },
            ConfigError::BreakBindsForeach { line: 51 },
            ConfigError::ForeachNested { line: 52 },
            ConfigError::MissingLifecycleOperand {
                step: "afkd_restart",
                line: 53,
                suggestion: Some("afkd_reload".into()),
            },
            ConfigError::MissingLifecycleOperand {
                step: "afkd_stop",
                line: 53,
                suggestion: None,
            },
            ConfigError::UnknownService {
                name: "媒体-ingst".into(),
                line: 54,
                suggestion: Some("媒体-ingest".into()),
            },
            ConfigError::UnknownService {
                name: "媒体".into(),
                line: 54,
                suggestion: None,
            },
            ConfigError::UnknownNamespace {
                kind: "service",
                name: "ingest".into(),
                namespace: "op".into(),
                line: 55,
                suggestion: Some("ops".into()),
            },
            ConfigError::UnknownNamespace {
                kind: "agent",
                name: "媒体".into(),
                namespace: "媒体".into(),
                line: 55,
                suggestion: None,
            },
            ConfigError::SelfStartNotAllowed { line: 56 },
            ConfigError::SelfWaitNotAllowed {
                step: "afkd_restart",
                line: 57,
            },
            ConfigError::TimeoutWithoutWait {
                step: "afkd_stop",
                line: 58,
            },
            ConfigError::KeyUnknownScope {
                scope: "overvew".into(),
                line: 59,
            },
            ConfigError::KeyUnknownAction {
                scope: "overview".into(),
                action: "service_frie".into(),
                line: 60,
            },
            ConfigError::KeyUnknownToken {
                token: "媒体".into(),
                line: 61,
            },
            ConfigError::KeySequenceUnsupported {
                atom: "g g".into(),
                line: 62,
            },
            ConfigError::KeyCtrlUppercase {
                chord: "ctrl-Q".into(),
                line: 63,
            },
            ConfigError::KeyCollision {
                key: "ctrl-r".into(),
                first: "reload".into(),
                second: "service_restart".into(),
                scope: "global".into(),
                line: 64,
            },
            ConfigError::Lang {
                line: 3,
                message: "unknown name \"sya\"".into(),
                rendered: "媒体/ingest.afkd:3:5: error: unknown name \"sya\"\n    sya(\"héllo 日本\")\n    ^^^\n  hint: did you mean \"say\"?\n".into(),
                json: "{}".into(),
            },
        ]
    }

    /// The catalogue-wide wording contract, walked over **every** variant rather than
    /// sampled: the four pinned-by-example tests above (`card_message_and_fix_note_are_pinned`,
    /// `card_message_omits_the_line_that_display_carries`,
    /// `line_is_none_for_the_path_located_variants`, `const_faults_are_pinned`) each
    /// prove one of these invariants for one variant; this proves all of them for all
    /// of them.
    ///
    /// It deliberately does **not** assert that `fix_note` is non-empty:
    /// `IncludeTooDeep`, `InvalidSetting` (whose provider hint is already folded into
    /// `problem`), a suggestion-less `UndefinedConst` and `InvalidStepProp`'s other
    /// kinds return `String::new()` **by design**, and the renderer then omits the
    /// `→` column. The exact wording of each variant stays the sampled tests' job.
    #[test]
    fn every_error_variant_words_its_card_and_fix_to_the_catalogue_contract() {
        let mut seen = std::collections::BTreeSet::new();
        for error in specimens() {
            let tag = tag(&error);
            seen.insert(tag);

            // 1. The card body is one trimmed, non-empty line — it is a column in an
            //    aligned card, so a newline or an edge space breaks the layout.
            let card = error.card_message();
            assert!(!card.is_empty(), "{tag}: empty card message");
            assert_eq!(card.trim(), card, "{tag}: card message is not trimmed");
            assert!(
                !card.contains('\n'),
                "{tag}: multi-line card message: {card}"
            );

            // 2. The card body never carries the `(line N)` suffix `Display` owns —
            //    the line lives in the card's own `file:line` column. The two-line
            //    faults still word both lines ("(lines 3 and 7)", "(first line 3,
            //    repeat line 7)"), which is a different, deliberate shape.
            assert!(
                !card.contains("(line "),
                "{tag}: card message carries Display's line suffix: {card}"
            );

            // 3. Only the path-located variants locate without a line.
            assert_eq!(
                error.line().is_none(),
                PATH_LOCATED.contains(&tag),
                "{tag}: line() disagrees with the path-located set"
            );

            // 4. A carried suggestion always reaches the operator, whether the arm
            //    returns it bare or folds it into a longer note.
            if let Some(hint) = error.suggestion() {
                let fix = error.fix_note();
                assert!(
                    fix.contains(&format!("Did you mean `{hint}`?")),
                    "{tag}: fix note drops the suggestion `{hint}`: {fix}"
                );
            }

            // 5. A non-empty fix note is a single trimmed line, for the same reason
            //    as the card body. (Empty is legal — see the doc comment.)
            let fix = error.fix_note();
            if !fix.is_empty() {
                assert_eq!(fix.trim(), fix, "{tag}: fix note is not trimmed");
                assert!(!fix.contains('\n'), "{tag}: multi-line fix note: {fix}");
            }

            // 6. The `Display` one-liner — the run-path banner's text — is never empty.
            assert!(!error.to_string().is_empty(), "{tag}: empty Display");
        }

        assert_eq!(
            seen.len(),
            VARIANT_COUNT,
            "every ConfigError variant needs a specimen in `specimens()`; witnessed: {seen:?}"
        );
    }

    /// ADR-0074's prose convention, walked over **every** variant: each
    /// `card_message`/`fix_note` opens on a capital or on a literal the reader wrote (a
    /// backticked identifier, a path, an `@{…}` reference, a digit), ends without a
    /// period, and carries no contraction. Errors and warnings render in the *same*
    /// aligned card, so this is the error half of one convention — its warning twin is
    /// `warning::tests::every_warning_variant_words_its_card_to_the_prose_convention`,
    /// and both call the one predicate in [`crate::report`].
    ///
    /// A new variant with no wording cannot slip past: `card_message` and `fix_note` are
    /// exhaustive matches on `self`, so an unworded variant fails to **compile** long
    /// before it can fail this walk (the count assert in the catalogue test above only
    /// catches a *removed* specimen, never a missing one).
    ///
    /// A `Lang` fault is the one exemption: its message is v2's own §18.1 wording
    /// (lowercase, like a compiler's), and a card shows it as the rendered block, never
    /// in the aligned columns this convention governs.
    #[test]
    fn every_error_variant_words_its_card_to_the_prose_convention() {
        for error in specimens() {
            let tag = tag(&error);
            if tag == "Lang" {
                continue;
            }
            crate::report::assert_card_prose(tag, "card_message", &error.card_message());
            crate::report::assert_card_prose(tag, "fix_note", &error.fix_note());
        }
    }
}
