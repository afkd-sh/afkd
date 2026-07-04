//! The configuration error type.
//!
//! Each variant carries the structured data a fault is about — line numbers,
//! names, paths. The `thiserror` `#[error("…")]` attribute owns the **canonical
//! one-line message**; the CLI's presentation layer (`render`) adds banner
//! styling on top of that message rather than re-phrasing the fault. So the
//! facts of a fault are phrased here, once, and only the styling lives in the
//! front-end. Loading reports the **first** problem it meets and stops; it does
//! not accumulate.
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

    /// A single-instance block was declared twice in one definition: a second
    /// `worker` in an agent or `trigger` in a service. A hard error rather than a
    /// silent overwrite — duplicate configuration is far more likely a mistake
    /// than an intent.
    #[error(
        "duplicate {keyword} block in {owner} {name}: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateBlock {
        /// The repeated block keyword (`worker` or `trigger`).
        keyword: String,
        /// The kind of definition it appeared in (`agent` or `service`).
        owner: String,
        /// Name of the owning definition.
        name: String,
        /// Line of the first (kept) block.
        first_line: usize,
        /// Line of the repeated block.
        second_line: usize,
    },

    /// Two top-level definitions share the same name (a hard error).
    #[error(
        "duplicate definition: {name} first defined at line {first_line}, \
         redefined at line {second_line}"
    )]
    DuplicateDefinition {
        /// The duplicated name.
        name: String,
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

    /// A single `service` block set both a preferred key and its deprecated alias —
    /// `work_dir` together with `root`, or `run` together with `on_trigger`. The two
    /// spell the same thing, so writing both is ambiguous (which lowering wins?); it
    /// is a hard, eager fault rather than a silent last-wins. The two pairs are
    /// independent: `work_dir` with `on_trigger` (one preferred, one deprecated) is
    /// legal and warns for the alias only.
    #[error(
        "service `{service}`: `{preferred}` and its deprecated alias `{deprecated}` \
         cannot both be set (line {line})"
    )]
    ConflictingServiceKeys {
        /// Name of the service that set both keys.
        service: String,
        /// The preferred key of the conflicting pair (`work_dir` or `run`).
        preferred: &'static str,
        /// The deprecated alias of the conflicting pair (`root` or `on_trigger`).
        deprecated: &'static str,
        /// Line of the second key that completed the conflict.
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

    /// An `if` guard did not begin with a command keyword (ADR-0038). The
    /// bare-string guard form (`if "<cmd>" { … }`) was removed; a guard must name
    /// its operation like any command step. `suggestion`, when present, is the
    /// `run_cmd` migration rebuilt from the offending text.
    #[error("if guard must begin with a command keyword, got {found} (line {line})")]
    GuardNotCommand {
        /// The offending leading token, as labelled by `describe` (e.g. `"cmd"`
        /// for a bare string, `cargo_test` for a bareword, or `end of input`).
        found: String,
        /// Line of the offending guard.
        line: usize,
        /// The `run_cmd` migration rebuilt from the offending text (`if run_cmd
        /// "<cmd>"`), when the guard carried a string or word to rebuild from;
        /// `None` for a degenerate guard (an empty `{` or end of input).
        suggestion: Option<String>,
    },

    /// The process-global top-level `sparkline_style` directive was declared more
    /// than once (in one file or across an `include`). A hard error rather than a
    /// silent override — the style is a single global choice — mirroring
    /// [`Self::DuplicateDefinition`]'s first + repeat reporting.
    #[error(
        "duplicate sparkline_style directive: first at line {first_line}, \
         repeated at line {second_line}"
    )]
    DuplicateSparklineStyle {
        /// Line of the first (kept) directive.
        first_line: usize,
        /// Line of the repeated directive.
        second_line: usize,
    },

    /// A top-level `sparkline_style` directive named a token no glyph style serves
    /// (e.g. `sparkline_style fancy`, or a mis-cased `Block`). Raised by the wiring
    /// layer (which owns the token↔style mapping), not the grammar: the config
    /// stores the token opaquely and only the TUI-aware app knows the valid set.
    /// The message deliberately does **not** enumerate the valid tokens — that list
    /// lives solely in `SparkStyle::from_token`.
    #[error("invalid sparkline_style value `{value}` (line {line})")]
    InvalidSparklineStyle {
        /// The unrecognized style token as written.
        value: String,
        /// Line of the offending directive.
        line: usize,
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
            | ConfigError::UnknownSandbox { suggestion, .. }
            | ConfigError::UnknownStep { suggestion, .. }
            | ConfigError::GuardNotCommand { suggestion, .. } => suggestion.as_deref(),
            _ => None,
        }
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
                suggestion: Some("run_agent".into()),
            }
            .suggestion(),
            Some("run_agent"),
        );

        // A carrier with no candidate answers None.
        assert_eq!(
            ConfigError::UnknownStep {
                word: "zzz".into(),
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
}
