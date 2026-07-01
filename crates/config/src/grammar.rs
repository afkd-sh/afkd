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
//! worker}` and `{root, trigger, on_trigger, init, cleanup}`): a key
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
//! A repeated `worker` block in an agent or `trigger` block in a service is
//! parse-recoverable (the grammar reads past the duplicate), so it too is
//! recorded — as a [`DuplicateBlock`] — and rejected by [`crate::validate`]
//! rather than silently overwriting the first.

use std::path::PathBuf;
use std::time::Duration;

use crate::cursor::{
    describe, expect_name, expect_open_brace, parse_duration, read_opt_value, read_u32, read_value,
    read_word, skip_statement, Cursor,
};
use crate::error::ConfigError;
use crate::lexer::{TokKind, Token};
use crate::model::*;
use crate::settings::{SettingsEntry, SettingsTree, SettingsValue};

/// Cap on how deeply blocks (`times`/`if`/`in_worktree`/`on_trigger`, and nested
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
const DEFINITION_KINDS: &[&str] = &["workflow", "service", "agent", "sandbox"];
/// Step keywords valid inside a workflow/service body. The execution-context
/// wrappers carry the `in_` prefix (`in_worktree`/`in_sandbox`/`in_parallel`,
/// ADR-0015 §3); `if`/`times`/`break` stay bare. `worktree` was renamed to
/// `in_worktree` (ADR-0015 §3): a config still using `worktree` faults as an
/// unknown step, earning an `in_worktree` "did you mean …?" hint.
const STEP_KEYWORDS: &[&str] = &[
    "run_agent",
    "run_workflow",
    "run_cmd",
    "file_exists",
    "delete_file",
    "delete_dir",
    "create_dir",
    "break",
    "in_worktree",
    "in_sandbox",
    "if",
    "times",
    "sleep",
    "in_parallel",
    "in_env",
    "fail",
];
/// The **command** step keywords (ADR-0033 §2): the fallible filesystem/shell
/// operations that take an operand plus an optional prop bag and may stand as an
/// `if` guard. A guard's leading word must be one of these keywords (ADR-0038);
/// any other leading token is a load-time fault.
const COMMAND_KEYWORDS: &[&str] = &[
    "run_cmd",
    "file_exists",
    "delete_file",
    "delete_dir",
    "create_dir",
];
/// Properties of a `service` block. `on_trigger`/`init`/`cleanup` are the
/// lifecycle step bodies (ADR-0012 §2): the per-fire body (`on_trigger`, formerly
/// `steps`), the once-at-start body (`init`), and the once-at-stop body
/// (`cleanup`). `steps` is **removed** — a config still using it is rejected as an
/// unknown service key (ADR-0012 §3, a hard break). The service-level `sandbox`
/// property is **removed** (ADR-0015 §3): confinement is applied only by wrapping
/// a region in `in_sandbox`, so a `sandbox` line here now faults as an unknown
/// service key.
const SERVICE_KEYS: &[&str] = &[
    "root",
    "trigger",
    "on_trigger",
    "init",
    "cleanup",
    "env",
    "autostart",
];
/// Properties of an `agent` block. The agent level is a fixed-key core block; vendor settings nest inside its `worker` block, so any
/// other key here is a recorded unknown property, not a setting.
const AGENT_KEYS: &[&str] = &["timeout", "worker"];
/// The override keys a `run_agent NAME { … }` block may carry (ADR-0007 §4.1/§6).
/// `prompt`/`prompt_file` are the call-site prompt; `timeout` retunes the
/// deadline; `worker { … }` is a **kindless** prop bag of worker-setting
/// overrides. Any other top-level key is an unknown-override fault with a "did you
/// mean …?" hint, exactly as in the agent body.
const AGENT_OVERRIDE_KEYS: &[&str] = &["prompt", "prompt_file", "timeout", "worker"];

/// The props a `run_cmd "…" { … }` prop bag may carry (ADR-0037/ADR-0040, the
/// minimal ADR-0033 command-step prop-bag slice). `timeout` bounds an awaited
/// command; `detached` (ADR-0040) launches it in the background and returns. Any
/// other key is an unknown-property fault with a "did you mean …?" hint, exactly
/// as in the agent override.
const RUN_CMD_KEYS: &[&str] = &["timeout", "detached"];

/// The boolean props each fallible command step declares (ADR-0033 §2). An
/// undeclared key is recorded as an [`UnknownProperty`] (with a did-you-mean
/// hint) and rejected by [`crate::validate`]; a declared key's value is validated
/// as a boolean at parse time. `file_exists` declares none — an empty bag is a
/// no-op and any key in it is undeclared.
const FILE_EXISTS_KEYS: &[&str] = &[];
const DELETE_FILE_KEYS: &[&str] = &["force"];
const DELETE_DIR_KEYS: &[&str] = &["recurse", "force"];
const CREATE_DIR_KEYS: &[&str] = &["create_parents"];

/// The typed props parsed out of a `run_cmd` prop bag (ADR-0037/ADR-0040):
/// `timeout` (default `None` ⇒ no deadline) and `detached` (default `false` ⇒
/// today's awaited behaviour). The two are mutually exclusive, enforced in
/// [`Productions::parse_run_cmd_props`].
#[derive(Default)]
struct RunCmdProps {
    timeout: Option<Duration>,
    detached: bool,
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
}

/// A repeated single-instance block recorded by the grammar for
/// [`crate::validate`] to reject: a second `worker` block in one agent or a
/// second `trigger` block in one service. The agent's `worker` and the service's
/// `trigger` each name a kind and nest that kind's settings, so the two share one
/// shape — and one duplicate-detection record.
pub(crate) struct DuplicateBlock {
    /// The repeated block keyword (`worker` or `trigger`).
    pub keyword: &'static str,
    /// The kind of definition it appeared in (`agent` or `service`).
    pub owner: &'static str,
    /// Name of the owning definition, for the diagnostic.
    pub name: String,
    /// Line of the first (kept) block.
    pub first_line: usize,
    /// Line of the repeated block.
    pub second_line: usize,
}

/// A top-level item: a file-local definition or a deferred `include` target.
///
/// Returning definitions and includes interleaved in source order lets the
/// driver splice an included file's definitions in at the exact point of
/// reference, preserving encounter order across the whole include graph.
pub(crate) enum Item {
    /// A workflow definition.
    Workflow(Workflow),
    /// A service definition, before its trigger is required (see [`RawService`]).
    Service(RawService),
    /// An agent definition (the generic [`Agent`] shell).
    Agent(Agent),
    /// A named confinement-policy definition (the vendor-blind [`Sandbox`]).
    Sandbox(Sandbox),
    /// An unresolved `include "target"` directive and the line it appears on.
    Include {
        /// The literal include target written in the source.
        target: String,
        /// Line the `include` directive appears on.
        line: usize,
    },
}

/// A service as parsed, before semantic validation.
///
/// The trigger is optional here: the "a service must have a trigger" rule is a
/// semantic check enforced by [`crate::validate`] over the merged config, not by
/// the grammar.
pub(crate) struct RawService {
    /// The service's top-level name.
    pub name: String,
    /// Source line of the definition header.
    pub line: usize,
    /// Working location; defaults to the current directory (`.`).
    pub root: PathBuf,
    /// The trigger shell, if one was declared.
    pub trigger: Option<Trigger>,
    /// Whether the service is armed and running at process boot (`autostart`,
    /// ADR-0043); defaults to `true` (an absent key ⇒ today's always-armed service).
    pub autostart: bool,
    /// The service-level environment baseline (`env { … }`, ADR-0023); empty by
    /// default.
    pub env: Vec<EnvBinding>,
    /// The body run once at service start (`init`, ADR-0012 §2); empty by default.
    pub init: Vec<Step>,
    /// The body run each time the trigger fires (`on_trigger`, formerly `steps` —
    /// ADR-0012 §3).
    pub on_trigger: Vec<Step>,
    /// The body run once at service stop (`cleanup`, ADR-0012 §2); empty by default.
    pub cleanup: Vec<Step>,
}

/// Parse one file's tokens into its top-level items.
///
/// Pure: no I/O, no cross-file state. Returns the first syntactic fault it meets.
pub(crate) fn parse(tokens: &[Token]) -> Result<ParsedFile, ConfigError> {
    let mut p = Productions {
        cur: Cursor::new(tokens),
        depth: 0,
        unknown: Vec::new(),
        duplicates: Vec::new(),
    };
    let items = p.parse_top_level()?;
    Ok(ParsedFile {
        items,
        unknown_props: p.unknown,
        duplicate_blocks: p.duplicates,
    })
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
}

impl Productions<'_> {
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
        });
        skip_statement(&mut self.cur);
    }

    /// Record a repeated single-instance block (`keyword`) in the `owner`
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
        });
    }

    /// Parse every top-level statement in one file into an ordered item list.
    fn parse_top_level(&mut self) -> Result<Vec<Item>, ConfigError> {
        let mut items = Vec::new();
        loop {
            self.cur.skip_separators();
            let Some(tok) = self.cur.peek().cloned() else {
                return Ok(items);
            };
            match &tok.kind {
                TokKind::RBrace | TokKind::LBrace => {
                    return Err(ConfigError::UnexpectedBrace { line: tok.line });
                }
                TokKind::Str(_) | TokKind::Prompt(_) => {
                    return Err(ConfigError::UnexpectedTopLevel {
                        word: describe(&tok.kind),
                        line: tok.line,
                    });
                }
                // A `,` is never part of the grammar (ADR-0007 §2.1).
                TokKind::Comma => return Err(ConfigError::StrayComma { line: tok.line }),
                // `skip_separators` already consumed any newline or `;`; unreachable.
                TokKind::Newline | TokKind::Semi => {
                    self.cur.bump();
                }
                TokKind::Word(w) => match w.as_str() {
                    "include" => items.push(self.parse_include()?),
                    "workflow" => {
                        self.cur.bump();
                        let wf = self.parse_workflow_def(tok.line)?;
                        items.push(Item::Workflow(wf));
                    }
                    "service" => {
                        self.cur.bump();
                        let svc = self.parse_service_def(tok.line)?;
                        items.push(Item::Service(svc));
                    }
                    "agent" => {
                        self.cur.bump();
                        let ag = self.parse_agent_def(tok.line)?;
                        items.push(Item::Agent(ag));
                    }
                    "sandbox" => {
                        self.cur.bump();
                        let sb = self.parse_sandbox_def(tok.line)?;
                        items.push(Item::Sandbox(sb));
                    }
                    _ => return Err(unknown_top_level(&self.cur, &tok)),
                },
            }
        }
    }

    /// Recognize an `include "target"` directive, returning it as a deferred
    /// target. The grammar does *not* read the referenced file.
    fn parse_include(&mut self) -> Result<Item, ConfigError> {
        let include_tok = self.cur.bump().cloned();
        let line = include_tok.map(|t| t.line).unwrap_or(0);
        match self.cur.peek().cloned() {
            Some(Token {
                kind: TokKind::Str(s),
                ..
            }) => {
                self.cur.bump();
                Ok(Item::Include { target: s, line })
            }
            _ => Err(ConfigError::UnexpectedTopLevel {
                word: "include".to_string(),
                line,
            }),
        }
    }

    fn parse_workflow_def(&mut self, line: usize) -> Result<Workflow, ConfigError> {
        let name = expect_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        let steps = self.parse_steps(open)?;
        Ok(Workflow { name, line, steps })
    }

    fn parse_service_def(&mut self, line: usize) -> Result<RawService, ConfigError> {
        let name = expect_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;

        let mut root = PathBuf::from(".");
        let mut trigger: Option<Trigger> = None;
        let mut env: Vec<EnvBinding> = Vec::new();
        let mut init: Vec<Step> = Vec::new();
        let mut on_trigger: Vec<Step> = Vec::new();
        let mut cleanup: Vec<Step> = Vec::new();
        // ADR-0043: absent ⇒ `true`, byte-for-byte today's always-armed service.
        let mut autostart = true;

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
                TokKind::Word(w) => match w.as_str() {
                    "root" => {
                        self.cur.bump();
                        root = PathBuf::from(read_value(&mut self.cur));
                    }
                    "trigger" => {
                        self.cur.bump();
                        let parsed = self.parse_trigger()?;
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
                    // `on_trigger` is the per-fire body (renamed from `steps`, §3);
                    // `init`/`cleanup` are once-per-lifetime. Following the existing
                    // service single-block idiom (e.g. `sandbox`), a repeated block
                    // here simply takes the last occurrence — there is no nested
                    // settings to lose, so no duplicate record is warranted.
                    "on_trigger" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        on_trigger = self.parse_steps(open)?;
                    }
                    "init" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        init = self.parse_steps(open)?;
                    }
                    "cleanup" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        cleanup = self.parse_steps(open)?;
                    }
                    // The service-level `env { … }` baseline (ADR-0023): a binding
                    // block (literals + `pass` passthroughs), not the vendor-blind
                    // settings tree. Following the service single-block idiom, a
                    // repeated block here simply takes the last occurrence.
                    "env" => {
                        self.cur.bump();
                        let open = expect_open_brace(&mut self.cur, tok.line)?;
                        env = self.parse_env_bindings(open)?;
                    }
                    // ADR-0043: the boot-arming flag, a bare-word boolean read through
                    // the shared `parse_bool`. A quoted value lexes as `Str` (so
                    // `read_word` yields `None`) and a missing value are both rejected
                    // the same way — a hard `InvalidServiceProp`, matching the
                    // step-level bool idiom (`detached`/`force`).
                    "autostart" => {
                        self.cur.bump();
                        let raw = read_word(&mut self.cur);
                        match raw.as_deref().and_then(crate::settings::parse_bool) {
                            Some(b) => autostart = b,
                            None => {
                                return Err(ConfigError::InvalidServiceProp {
                                    prop: "autostart",
                                    value: raw.unwrap_or_default(),
                                    line: tok.line,
                                })
                            }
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

        Ok(RawService {
            name,
            line,
            root,
            trigger,
            autostart,
            env,
            init,
            on_trigger,
            cleanup,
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
        let name = expect_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;
        let policy = self.parse_settings_block(open)?;
        Ok(Sandbox { name, line, policy })
    }

    /// Parse a `trigger <kind> { <generic settings> }` into a vendor-blind
    /// [`Trigger`] shell. Any `<kind>` word is accepted; whether a provider
    /// serves it is decided by the wiring layer, not the grammar (ADR-0006 §6).
    fn parse_trigger(&mut self) -> Result<Trigger, ConfigError> {
        let (kind, line) = match self.cur.peek().cloned() {
            Some(Token {
                kind: TokKind::Word(w),
                line,
            }) => {
                self.cur.bump();
                (w, line)
            }
            Some(t) => return Err(ConfigError::UnexpectedBrace { line: t.line }),
            None => {
                return Err(ConfigError::UnexpectedTopLevel {
                    word: "trigger".into(),
                    line: 0,
                })
            }
        };
        let open = expect_open_brace(&mut self.cur, line)?;
        let settings = self.parse_settings_block(open)?;
        Ok(Trigger {
            kind,
            line,
            settings,
        })
    }

    /// Parse an `agent <name> { … }` into a vendor-blind [`Agent`] shell.
    ///
    /// The agent level is a **fixed-key core block** with `AGENT_KEYS = {timeout,
    /// worker}`, isomorphic to a service's `{root, trigger,
    /// on_trigger, …}`:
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
        let name = expect_name(&mut self.cur, line)?;
        let open = expect_open_brace(&mut self.cur, line)?;

        let mut worker_kind = String::new();
        let mut timeout = Duration::from_secs(3600);
        let mut skills: Vec<String> = Vec::new();
        let mut settings = SettingsTree::default();
        let mut worker_line: Option<usize> = None;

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
                TokKind::Word(w) => {
                    let key = w.clone();
                    let kline = tok.line;
                    self.cur.bump();
                    match key.as_str() {
                        "timeout" => {
                            timeout = read_word(&mut self.cur)
                                .as_deref()
                                .and_then(parse_duration)
                                .unwrap_or(Duration::from_secs(3600));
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
        Ok(Agent {
            name,
            line,
            worker_kind,
            timeout,
            skills,
            settings,
        })
    }

    /// Parse the tail of a `worker` statement: an optional bare-word kind followed
    /// by an optional `{ … }` settings block. Returns the kind (empty when
    /// omitted) and the block's settings (empty when no block is written).
    ///
    /// The block, when present, must open on the same line as `worker` (a newline
    /// ends a block-less `worker` statement), so a bare `worker` and a following
    /// agent key never get mistaken for one statement.
    fn parse_worker_block(&mut self, line: usize) -> Result<(String, SettingsTree), ConfigError> {
        let kind = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::Word(_))) {
            read_word(&mut self.cur).unwrap_or_default()
        } else {
            String::new()
        };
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
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            self.depth -= 1;
            return Err(ConfigError::NestingTooDeep {
                line: open,
                limit: MAX_NESTING_DEPTH,
            });
        }
        let result = self.parse_settings_block_body(open);
        self.depth -= 1;
        result
    }

    /// The body of [`Self::parse_settings_block`], without the depth bookkeeping.
    fn parse_settings_block_body(&mut self, open: usize) -> Result<SettingsTree, ConfigError> {
        let mut entries: Vec<SettingsEntry> = Vec::new();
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
        Ok(SettingsTree::from_entries(entries))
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
        let open = self.cur.bump().map(|t| t.line).unwrap_or(fallback);
        self.parse_settings_block(open)
    }

    /// Parse a `{ … }` block of steps, given the line of its opening brace.
    ///
    /// Tracks nesting depth so deeply nested blocks fault cleanly with
    /// [`ConfigError::NestingTooDeep`] instead of overflowing the stack.
    fn parse_steps(&mut self, open: usize) -> Result<Vec<Step>, ConfigError> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            self.depth -= 1;
            return Err(ConfigError::NestingTooDeep {
                line: open,
                limit: MAX_NESTING_DEPTH,
            });
        }
        let result = self.parse_steps_body(open);
        self.depth -= 1;
        result
    }

    /// The body of [`Self::parse_steps`], without the depth bookkeeping.
    fn parse_steps_body(&mut self, open: usize) -> Result<Vec<Step>, ConfigError> {
        let mut steps = Vec::new();
        loop {
            self.cur.skip_separators();
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(steps);
                }
                TokKind::Word(_) => steps.push(self.parse_step()?),
                other => {
                    return Err(ConfigError::UnknownStep {
                        word: describe(other),
                        line: tok.line,
                        suggestion: None,
                    })
                }
            }
        }
    }

    fn parse_step(&mut self) -> Result<Step, ConfigError> {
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
                let name = expect_name(&mut self.cur, line)?;
                // The override block is optional (`run_agent NAME override?`,
                // ADR-0007 §6). The `{` must open on the same line as the name (a
                // newline ends a block-less call), mirroring `worker`'s optional
                // block, so a bare `run_agent NAME` never mistakes a following
                // step's block for its override.
                let over = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
                    let open = self.cur.bump().map(|t| t.line).unwrap_or(line);
                    self.parse_run_agent_override(open)?
                } else {
                    AgentOverride::default()
                };
                Ok(Step::RunAgent { name, over })
            }
            "run_workflow" => Ok(Step::RunWorkflow {
                name: read_value(&mut self.cur),
            }),
            "run_cmd" | "file_exists" | "delete_file" | "delete_dir" | "create_dir" => {
                // The fallible command steps (ADR-0033 §2): an operand then an
                // optional same-line prop bag. Shared with the `if`-guard form via
                // `parse_command_like`; in statement position the bag is never
                // ambiguous (a same-line `{` is always the bag).
                self.parse_command_like(&w, false, line)
            }
            "break" => Ok(Step::Break { line }),
            "in_worktree" => {
                // `in_worktree <rev> { steps }` (ADR-0015 §3): an execution-context
                // wrapper. The `<rev>` is the revision the copy is cut from, read as
                // a value-only operand; the optional `from` keyword was dropped, so
                // the bare revision expression follows the keyword directly.
                let rev = read_value(&mut self.cur);
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open)?;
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
                let body = self.parse_steps(open)?;
                Ok(Step::InSandbox { name, body })
            }
            "if" => {
                // `if [not] <guard> { body } [else { else_body }]` (ADR-0033 §2,
                // ADR-0039). The guard is a command step, evaluated for truthiness;
                // its leading command keyword selects the typed-command guard (with
                // its own optional bag); a non-keyword guard is a load-time fault
                // (ADR-0038). A leading `not` inverts the test and a trailing `else`
                // adds the branch run when the guard does not hold — both recognized
                // only positionally here, never as step keywords.
                let negate = matches!(
                    self.cur.peek().map(|t| &t.kind),
                    Some(TokKind::Word(w)) if w == "not"
                );
                if negate {
                    self.cur.bump();
                }
                let guard = self.parse_guard(line)?;
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open)?;
                // A trailing `else` must follow the body's `}` directly (same line);
                // otherwise the block loop reads the next statement as usual.
                let else_body = if matches!(
                    self.cur.peek().map(|t| &t.kind),
                    Some(TokKind::Word(w)) if w == "else"
                ) {
                    self.cur.bump();
                    let else_open = expect_open_brace(&mut self.cur, line)?;
                    self.parse_steps(else_open)?
                } else {
                    Vec::new()
                };
                Ok(Step::If {
                    guard: Box::new(guard),
                    negate,
                    body,
                    else_body,
                })
            }
            "times" => {
                let times = if matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::Word(_))) {
                    read_u32(&mut self.cur).unwrap_or(1)
                } else {
                    1
                };
                let open = expect_open_brace(&mut self.cur, line)?;
                let body = self.parse_steps(open)?;
                Ok(Step::Repeat { times, body })
            }
            "sleep" => {
                // `sleep <duration>`: a value-only leaf (ADR-0009 §7). The bare
                // word after `sleep` is parsed by the existing `parse_duration`
                // (`10s`/`15m`/`1h`) — no new value syntax. A missing or malformed
                // duration falls back to a zero wait (an immediate no-op), the same
                // lenient leaf-step idiom `times`'s bad count (→ 1) and the agent
                // `timeout`'s bad value (→ default) use: a typo degrades to a
                // harmless default rather than minting a new error surface.
                let dur = read_word(&mut self.cur)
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
                let body = self.parse_steps(open)?;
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
                let body = self.parse_steps(body_open)?;
                Ok(Step::InEnv { bindings, body })
            }
            "fail" => {
                // `fail` / `fail "reason"` (ADR-0039 §2): abort the sequence with an
                // explicit fault. The optional reason is a **same-line quoted string
                // only** (D1): a bareword/`{`/`,` operand is rejected, while a
                // newline/`;`/`}`/EOF ends the bare form (`reason: None`). `file` is
                // stamped at splice; `line` is the `fail` keyword's line, as `break`.
                let reason = match self.cur.peek().cloned() {
                    Some(Token {
                        kind: TokKind::Str(s),
                        ..
                    }) => {
                        self.cur.bump();
                        Some(s)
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
            _ => Err(ConfigError::UnknownStep {
                suggestion: crate::suggest::nearest(&w, STEP_KEYWORDS),
                word: w,
                line,
            }),
        }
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
        loop {
            self.cur.skip_separators();
            let Some(tok) = self.cur.peek().cloned() else {
                return Err(ConfigError::UnclosedBlock { line: open });
            };
            match &tok.kind {
                TokKind::RBrace => {
                    self.cur.bump();
                    return Ok(over);
                }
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
                    over.timeout = read_word(&mut self.cur).as_deref().and_then(parse_duration);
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
    /// bare-word boolean read through the shared [`parse_bool`](crate::settings::parse_bool),
    /// so a quoted value lexes as [`TokKind::Str`], `read_word` yields `None`, and the
    /// prop is rejected the same way a bad bool value is. `detached` and `timeout`
    /// are **mutually exclusive** (a detached step never waits, so a deadline could
    /// never fire): setting the second of the two is a
    /// [`ConfigError::MutuallyExclusiveProps`], reported at that prop's line so
    /// order does not matter (OQ3). An undeclared key takes the same
    /// lenient-record-then-reject path (`skip_unknown`) an unknown `run_agent`
    /// override key does, surfacing as [`ConfigError::UnknownProperty`] with the
    /// did-you-mean hint at validate time.
    fn parse_run_cmd_props(&mut self, open: usize) -> Result<RunCmdProps, ConfigError> {
        let mut props = RunCmdProps::default();
        loop {
            self.cur.skip_separators();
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
                    let raw = read_word(&mut self.cur);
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
                    // A bare word only: a quoted value lexes as `Str`, so `read_word`
                    // yields `None` and the prop is rejected as a bad boolean.
                    let raw = read_word(&mut self.cur);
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

    /// Parse an `if` guard (ADR-0033 §2): the command the conditional evaluates
    /// for truthiness, read before the mandatory `{ body }`.
    ///
    /// A leading **command keyword** selects the typed-command form, parsed by
    /// [`Self::parse_command_like`] in guard position so its own optional prop bag
    /// is read only when a second block (the body) follows. Any other leading
    /// token is a load-time fault ([`ConfigError::GuardNotCommand`], ADR-0038):
    /// the bare-string guard form was removed, so a guard must name its command.
    fn parse_guard(&mut self, line: usize) -> Result<Step, ConfigError> {
        if let Some(Token {
            kind: TokKind::Word(w),
            ..
        }) = self.cur.peek().cloned()
        {
            if COMMAND_KEYWORDS.contains(&w.as_str()) {
                self.cur.bump();
                return self.parse_command_like(&w, true, line);
            }
        }
        // Not a command keyword: the removed bare-string form. Report the first
        // fault and stop, rebuilding a `run_cmd` migration hint from the offending
        // text where one exists (a quoted string or a bareword).
        let (found, suggestion) = match self.cur.peek().map(|t| t.kind.clone()) {
            Some(TokKind::Str(s)) => (describe(&TokKind::Str(s.clone())), Some(s)),
            Some(TokKind::Word(w)) => (describe(&TokKind::Word(w.clone())), Some(w)),
            Some(other) => (describe(&other), None),
            None => ("end of input".to_string(), None),
        };
        Err(ConfigError::GuardNotCommand {
            found,
            line: self.cur.peek().map(|t| t.line).unwrap_or(line),
            suggestion: suggestion.map(|text| format!("if run_cmd \"{text}\"")),
        })
    }

    /// Parse one fallible command step (ADR-0033 §2) given its already-consumed
    /// `keyword`: the operand (the command line or path) then its optional prop
    /// bag. `in_guard` controls bag association — see [`Self::wants_bag`].
    ///
    /// `run_cmd` keeps its typed `timeout` bag ([`Self::parse_run_cmd_props`]); the
    /// filesystem verbs read a boolean prop bag ([`Self::parse_bool_props`]) against
    /// their declared key set. `file_exists` declares no props, so its bag is
    /// parsed-and-validated (any key rejected, an empty bag a no-op) but nothing is
    /// stored on the variant.
    fn parse_command_like(
        &mut self,
        keyword: &str,
        in_guard: bool,
        line: usize,
    ) -> Result<Step, ConfigError> {
        match keyword {
            "run_cmd" => {
                let cmd = read_value(&mut self.cur);
                let props = if self.wants_bag(in_guard) {
                    let open = self.cur.bump().map(|t| t.line).unwrap_or(line);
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
            "file_exists" => {
                let path = read_value(&mut self.cur);
                // No declared props: parse-and-reject the bag, store nothing.
                self.command_bag(in_guard, "file_exists", FILE_EXISTS_KEYS, line)?;
                Ok(Step::FileExists { path })
            }
            "delete_file" => {
                let path = read_value(&mut self.cur);
                let props = self.command_bag(in_guard, "delete_file", DELETE_FILE_KEYS, line)?;
                Ok(Step::DeleteFile { path, props })
            }
            "delete_dir" => {
                let path = read_value(&mut self.cur);
                let props = self.command_bag(in_guard, "delete_dir", DELETE_DIR_KEYS, line)?;
                Ok(Step::DeleteDir { path, props })
            }
            "create_dir" => {
                let path = read_value(&mut self.cur);
                let props = self.command_bag(in_guard, "create_dir", CREATE_DIR_KEYS, line)?;
                Ok(Step::CreateDir { path, props })
            }
            // The caller (`parse_step`/`parse_guard`) only dispatches command keywords.
            other => unreachable!("parse_command_like on non-command keyword `{other}`"),
        }
    }

    /// Whether the next token opens this command's prop bag (ADR-0033 §2).
    ///
    /// The bag's `{` must be the next token (a same-line brace — `read_value` stops
    /// before a newline). In **statement** position that is unambiguously the bag.
    /// In **guard** position the conditional's own `{ body }` is also a same-line
    /// block, so the bag is consumed only when a *second* block follows it (the
    /// body): `if delete_dir "p" { force true } { … }` ⇒ bag + body, while
    /// `if file_exists "p" { break }` ⇒ body only.
    fn wants_bag(&self, in_guard: bool) -> bool {
        if !matches!(self.cur.peek().map(|t| &t.kind), Some(TokKind::LBrace)) {
            return false;
        }
        !in_guard || self.cur.block_followed_by_block()
    }

    /// Read this command's optional prop bag, returning the stored [`SettingsTree`]
    /// (empty when no bag is present). Shared by the boolean-prop verbs.
    fn command_bag(
        &mut self,
        in_guard: bool,
        step: &'static str,
        declared: &[&str],
        line: usize,
    ) -> Result<SettingsTree, ConfigError> {
        if self.wants_bag(in_guard) {
            let open = self.cur.bump().map(|t| t.line).unwrap_or(line);
            self.parse_bool_props(step, declared, open)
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
    fn parse_bool_props(
        &mut self,
        step: &'static str,
        declared: &[&str],
        open: usize,
    ) -> Result<SettingsTree, ConfigError> {
        let mut entries: Vec<SettingsEntry> = Vec::new();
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
                TokKind::Word(w) if declared.contains(&w.as_str()) => {
                    let key = w.clone();
                    self.cur.bump();
                    let raw = read_word(&mut self.cur);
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

    /// ADR-0040: a `detached` value that is not a bare-word boolean is a
    /// hard load error. A quoted `"true"` lexes as a `Str`, so `read_word` yields
    /// `None`; a bare non-boolean word (`maybe`) fails `parse_bool`; a
    /// key with no value at all is likewise rejected. All are `InvalidStepProp`
    /// naming the `boolean` expectation.
    #[test]
    fn run_cmd_bad_detached_value_is_a_load_error() {
        for (src, value) in [
            (r#"workflow w { run_cmd "x" { detached "true" } }"#, ""),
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
            r#"workflow w { run_cmd "x" { detached true timeout 300ms } }"#,
            r#"workflow w { run_cmd "x" { timeout 300ms detached true } }"#,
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
            r#"workflow w { run_cmd "x" { detached false timeout 300ms } }"#,
            r#"workflow w { run_cmd "x" { timeout 300ms detached false } }"#,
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
    /// command (`file_exists`) parses as such; the removed bare-string form
    /// (`if "test -f p"`) is a load-time `GuardNotCommand` fault carrying the
    /// `run_cmd` migration hint.
    #[test]
    fn if_guard_requires_a_command_keyword() {
        match only_step(r#"workflow w { if file_exists "p" { break } }"#) {
            Step::If { guard, body, .. } => {
                assert_eq!(*guard, Step::FileExists { path: "p".into() });
                assert!(matches!(body.as_slice(), [Step::Break { .. }]));
            }
            other => panic!("expected if with a file_exists guard, got {other:?}"),
        }
        match load(r#"workflow w { if "test -f p" { break } }"#).unwrap_err() {
            ConfigError::GuardNotCommand { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some(r#"if run_cmd "test -f p""#));
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
    }

    /// Degenerate non-keyword guards fault cleanly (no panic). A bareword
    /// (`if cargo_test`) rebuilds a `run_cmd` hint; an empty guard (`if {`), with
    /// no text to rebuild from, faults with no hint.
    #[test]
    fn if_guard_rejects_degenerate_non_keyword_guards() {
        match load(r#"workflow w { if cargo_test { break } }"#).unwrap_err() {
            ConfigError::GuardNotCommand { suggestion, .. } => {
                assert_eq!(suggestion.as_deref(), Some(r#"if run_cmd "cargo_test""#));
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
        match load(r#"workflow w { if { break } }"#).unwrap_err() {
            ConfigError::GuardNotCommand { suggestion, .. } => {
                assert_eq!(suggestion, None);
            }
            other => panic!("expected GuardNotCommand, got {other:?}"),
        }
    }

    /// A guard command carrying its own prop bag,
    /// `if delete_dir "p" { force true } { … }` — the first block is the bag, the
    /// second is the body. The same-line rule alone cannot tell them apart (the
    /// body is also same-line), so `block_followed_by_block` disambiguates.
    #[test]
    fn if_guard_command_with_a_prop_bag_then_a_body_disambiguates() {
        match only_step(r#"workflow w { if delete_dir "p" { force true } { break } }"#) {
            Step::If { guard, body, .. } => match *guard {
                Step::DeleteDir { path, props } => {
                    assert_eq!(path, "p");
                    assert!(props.bool("force").unwrap());
                    assert!(matches!(body.as_slice(), [Step::Break { .. }]));
                }
                other => panic!("expected delete_dir guard, got {other:?}"),
            },
            other => panic!("expected if, got {other:?}"),
        }
    }

    /// A guard command with **no** bag must not swallow the body as its bag —
    /// `if file_exists "p" { break }` reads `{ break }` as the body, not a (empty)
    /// prop bag, leaving the guard prop-free.
    #[test]
    fn if_guard_command_without_a_bag_keeps_the_block_as_the_body() {
        match only_step(r#"workflow w { if delete_file "p" { break } }"#) {
            Step::If { guard, body, .. } => match *guard {
                Step::DeleteFile { path, props } => {
                    assert_eq!(path, "p");
                    assert!(props.is_empty(), "the body block is not the bag");
                    assert!(matches!(body.as_slice(), [Step::Break { .. }]));
                }
                other => panic!("expected delete_file guard, got {other:?}"),
            },
            other => panic!("expected if, got {other:?}"),
        }
    }

    // ---- ADR-0039: `if not`, `else`, `fail` ---------------------------------

    /// A1: a leading `not` sets `negate` on the `if`, over a command guard.
    #[test]
    fn if_not_parses_with_negate_true_over_a_command_guard() {
        match only_step(r#"workflow w { if not file_exists "p" { break } }"#) {
            Step::If {
                guard,
                negate,
                body,
                else_body,
            } => {
                assert!(negate, "leading `not` sets negate");
                assert_eq!(*guard, Step::FileExists { path: "p".into() });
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
                negate,
                body,
                else_body,
                ..
            } => {
                assert!(!negate);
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
    /// keyword's line (here line 3 of the source).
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
    }

    /// A4: a non-string `fail` operand (a `{` or a bareword) is a load fault — the
    /// reason must be a same-line quoted string (D1). Asserts the fault, not a
    /// bespoke message.
    #[test]
    fn malformed_fail_operand_is_a_load_fault() {
        assert!(load(r#"workflow w { fail { } }"#).is_err());
        assert!(load(r#"workflow w { fail bareword }"#).is_err());
    }

    /// A5: `not` and `else` are recognized only positionally inside `if` — a bare
    /// `not` statement and a leading `else` block each fall through to an unknown
    /// step, no bespoke diagnostic.
    #[test]
    fn bare_not_and_leading_else_are_unknown_step() {
        assert!(matches!(
            load(r#"workflow w { not file_exists "p" { break } }"#).unwrap_err(),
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

    /// An empty bag is a no-op equivalent to omitting it (`file_exists "p" {}`
    /// equals bare `file_exists "p"`).
    #[test]
    fn empty_prop_bag_equals_no_bag() {
        assert_eq!(
            only_step(r#"workflow w { file_exists "p" {} }"#),
            only_step(r#"workflow w { file_exists "p" }"#),
        );
        assert_eq!(
            only_step(r#"workflow w { file_exists "p" {} }"#),
            Step::FileExists { path: "p".into() },
        );
    }

    /// An undeclared prop is a config-load error. `file_exists` declares no
    /// props, so any key is undeclared; a near-typo of a declared key carries the
    /// did-you-mean hint, the context naming the command.
    #[test]
    fn undeclared_command_prop_is_a_load_error() {
        match load(r#"workflow w { file_exists "p" { force true } }"#).unwrap_err() {
            ConfigError::UnknownProperty {
                key,
                context,
                suggestion,
                ..
            } => {
                assert_eq!(key, "force");
                assert_eq!(context, "file_exists");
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
              file_exists plan.md
              delete_file scratch.txt
              in_worktree origin/main {
                if run_cmd "test -f x" { break }
                times 3 { run_cmd "loop" }
              }
            }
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
            Step::FileExists {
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
        // longer a step, so it faults as unknown. (No "did you mean …?" hint: the
        // rename adds the `in_` prefix — three edits — past the near-typo bound.)
        let err = load("workflow w {\n  worktree origin/main { }\n}\n").unwrap_err();
        match err {
            ConfigError::UnknownStep { word, .. } => assert_eq!(word, "worktree"),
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
              env { FOO "bar"  BAZ "qux" }
              on_trigger { run_cmd "true" }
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
        let cfg =
            load(r#"service s { trigger interval { } on_trigger { run_cmd "true" } }"#).unwrap();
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
            "workflow w {\n  run_agent a {\n    prompt \"\"\"\n      line one\n        indented\n      line three\n    \"\"\"\n  }\n}\n",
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
        let cfg = load(r#"workflow w { run_agent a { prompt_file "task.md" } }"#).unwrap();
        assert_eq!(
            cfg.workflows[0].steps[0],
            run_agent("a", Prompt::File("task.md".into()))
        );
    }

    #[test]
    fn run_agent_without_prompt_defaults_to_empty() {
        let cfg = load(r#"workflow w { run_agent a { } }"#).unwrap();
        assert_eq!(cfg.workflows[0].steps[0], run_agent("a", Prompt::Empty));
    }

    #[test]
    fn run_agent_without_an_override_block_is_a_bare_call() {
        // `run_agent NAME override?`: the override is optional (ADR-0007 §6); a
        // bare call followed by another step carries the default empty override.
        let cfg = load("workflow w {\n  run_agent a\n  run_cmd \"true\"\n}\n").unwrap();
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
            r#"workflow w { run_agent coder { prompt """ship it"""; timeout 5m; worker { model opus; effort high } } }"#,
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
        let cfg = load(r#"workflow w { run_agent coder { prompt """go""" } }"#).unwrap();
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
        let cfg =
            load(r#"service s { trigger interval { } on_trigger { run_cmd "true" } }"#).unwrap();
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
    fn service_on_trigger_init_and_cleanup_parse_into_their_fields() {
        // ADR-0012 §2: `init`/`on_trigger`/`cleanup` each read a `{ body }` via the
        // exact step-body grammar. Here all three are present and parse into the
        // matching `Service` fields, in their declared order.
        let cfg = load(
            r#"
            service s {
              init { run_cmd "mkdir -p .cache" }
              trigger interval { every 1h }
              on_trigger { run_workflow ship }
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
        let cfg =
            load(r#"service s { trigger interval { } on_trigger { run_cmd "true" } }"#).unwrap();
        let svc = &cfg.services[0];
        assert!(svc.init.is_empty());
        assert!(svc.cleanup.is_empty());
        assert_eq!(svc.on_trigger.len(), 1);
    }

    // ---- ADR-0043 service `autostart` property ---------------------------------

    /// A service with no `autostart` key defaults to `true` — byte-for-byte
    /// today's always-armed service.
    #[test]
    fn service_without_autostart_defaults_true() {
        let cfg =
            load(r#"service s { trigger interval { } on_trigger { run_cmd "true" } }"#).unwrap();
        assert!(cfg.services[0].autostart);
    }

    /// An explicit `autostart true` (and every other accepted-true token of the
    /// shared `parse_bool` vocabulary) parses to `true`.
    #[test]
    fn autostart_true_parses_true() {
        for token in ["true", "yes", "1", "on"] {
            let src = format!(
                r#"service s {{ autostart {token} trigger interval {{ }} on_trigger {{ run_cmd "true" }} }}"#
            );
            assert!(load(&src).unwrap().services[0].autostart, "for {token}");
        }
    }

    /// Every accepted-false token parses to `false`.
    #[test]
    fn autostart_false_parses_false() {
        for token in ["false", "no", "0", "off"] {
            let src = format!(
                r#"service s {{ autostart {token} trigger interval {{ }} on_trigger {{ run_cmd "true" }} }}"#
            );
            assert!(!load(&src).unwrap().services[0].autostart, "for {token}");
        }
    }

    /// A non-boolean, a quoted value (a `Str` token ⇒ `read_word`
    /// yields `None`), and a bare `autostart` with no value are each a hard load error
    /// (`InvalidServiceProp` naming the `autostart` prop), never a silent default.
    #[test]
    fn autostart_bad_value_is_a_load_error() {
        for (src, value) in [
            (
                r#"service s { autostart maybe trigger interval { } on_trigger { run_cmd "true" } }"#,
                "maybe",
            ),
            (
                r#"service s { autostart "true" trigger interval { } on_trigger { run_cmd "true" } }"#,
                "",
            ),
            (
                "service s { autostart\n trigger interval { } on_trigger { run_cmd \"true\" } }",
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
                // `steps` among the service keys — `on_trigger` is 9 edits away, the
                // nearest (`init`) is 5 — so no did-you-mean is offered. The hard
                // break still stands: `steps` is rejected as an unknown key, which is
                // the contract that matters (ADR-0012 §3).
                assert_eq!(suggestion, None);
            }
            other => panic!("expected unknown-property for `steps`, got {other:?}"),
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
                on_start {
                  place "In Progress" { at top }
                }
                on_finish {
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
        let on_start = t.settings.block("on_start").expect("on_start is a block");
        assert_eq!(on_start.scalar("place").unwrap(), "In Progress");
        let place = on_start.block("place").expect("place carries a block");
        assert!(place.opt_scalar("to").is_none());
        assert_eq!(place.scalar("at").unwrap(), "top");

        // A block carrying a bare flag plus a second value+block entry.
        let on_finish = t.settings.block("on_finish").expect("on_finish is a block");
        assert!(on_finish.flag("mark_done"));
        assert_eq!(on_finish.scalar("place").unwrap(), "Review");
        let place2 = on_finish.block("place").expect("place carries a block");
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
    fn value_and_block_coexist_without_a_fold() {
        // `move_to "Done" { at top }` keeps its scalar value AND its block as
        // separate parts — the old `to` fold is gone (ADR-0007 §2.3).
        let cfg =
            load(r#"service s { trigger ticker { on_finish { move_to "Done" { at top } } } }"#)
                .unwrap();
        let on_finish = cfg.services[0]
            .trigger
            .settings
            .block("on_finish")
            .expect("on_finish is a block");
        assert_eq!(on_finish.scalar("move_to").unwrap(), "Done");
        let pos = on_finish.block("move_to").expect("move_to carries a block");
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
    fn service_sandbox_property_is_now_an_unknown_service_key() {
        // ADR-0015 §3 removed the service-level `sandbox` property: confinement is
        // applied only by an `in_sandbox` scoping step, so a `sandbox` line inside a
        // service body is recorded as an unknown property and rejected by validate.
        let err = load(
            r#"
            sandbox repo-only { network none }
            service s {
              sandbox repo-only
              trigger interval { }
              on_trigger { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownProperty { key, context, .. } => {
                assert_eq!(key, "sandbox");
                assert_eq!(context, "service");
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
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
    fn include_without_a_string_target_is_unexpected() {
        // `include` expecting a quoted target but meeting a bare word (or EOF) is
        // an UnexpectedTopLevel, not a silent skip.
        let err = load("include afkd.conf\n").unwrap_err();
        match err {
            ConfigError::UnexpectedTopLevel { word, line } => {
                assert_eq!(word, "include");
                assert_eq!(line, 1);
            }
            other => panic!("expected UnexpectedTopLevel, got {other:?}"),
        }
        // A dangling `include` at EOF takes the same path.
        assert!(matches!(
            load("include\n").unwrap_err(),
            ConfigError::UnexpectedTopLevel { .. }
        ));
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
        let err = load("service s {\n  root \"/x\"\n").unwrap_err();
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
        let cfg = load("workflow w {\n  run_agent a {\n    worker\n  }\n}\n").unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent { over, .. } => {
                assert!(over.worker.is_empty());
                assert!(!over.retunes());
            }
            other => panic!("expected run_agent, got {other:?}"),
        }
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

    /// A `run_agent` prompt: empty, inline, or file — never the triple-quoted form,
    /// whose dedent transform would (intentionally) not round-trip verbatim.
    fn arb_prompt() -> impl Strategy<Value = Prompt> {
        prop_oneof![
            Just(Prompt::Empty),
            safe_value().prop_map(Prompt::Inline),
            safe_value().prop_map(Prompt::File),
        ]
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
            safe_value().prop_map(|name| Step::RunWorkflow { name }),
            safe_value().prop_map(|path| Step::FileExists { path }),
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
            (ident(), arb_prompt()).prop_map(|(name, prompt)| Step::RunAgent {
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
                // The `if` guard is generated as a `run_cmd` command guard (no
                // timeout): the form the round-trip proves unchanged. The other
                // typed-command guards have dedicated unit tests.
                (safe_value(), body.clone()).prop_map(|(cmd, body)| Step::If {
                    guard: Box::new(Step::RunCmd {
                        cmd,
                        timeout: None,
                        detached: false
                    }),
                    negate: false,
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

    fn ser_step(step: &Step, out: &mut String) {
        match step {
            Step::RunCmd { cmd, .. } => out.push_str(&format!("run_cmd \"{}\"", esc(cmd))),
            Step::RunWorkflow { name } => out.push_str(&format!("run_workflow \"{}\"", esc(name))),
            Step::FileExists { path } => out.push_str(&format!("file_exists \"{}\"", esc(path))),
            // The verbs are generated with an empty `props`, so serialize the bare
            // operand form (no prop bag).
            Step::DeleteFile { path, .. } => {
                out.push_str(&format!("delete_file \"{}\"", esc(path)))
            }
            Step::DeleteDir { path, .. } => out.push_str(&format!("delete_dir \"{}\"", esc(path))),
            Step::CreateDir { path, .. } => out.push_str(&format!("create_dir \"{}\"", esc(path))),
            Step::Break { .. } => out.push_str("break"),
            Step::Sleep { dur } => out.push_str(&format!("sleep {}s", dur.as_secs())),
            Step::RunAgent { name, over } => {
                out.push_str(&format!("run_agent {name} {{\n"));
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
                negate,
                body,
                else_body,
            } => {
                // Serialize the guard as a command, then the body block. A generated
                // `run_cmd` guard renders `if run_cmd "…" { … }`, which parses back to
                // the same guard step. `negate`/`else_body` are rendered faithfully
                // (the generator leaves them `false`/empty, but the serializer stays
                // honest so it round-trips any `Step::If`).
                out.push_str("if ");
                if *negate {
                    out.push_str("not ");
                }
                ser_step(guard, out);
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
                negate,
                body,
                else_body,
            } => Some(Step::If {
                guard: guard.clone(),
                negate: *negate,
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
    fn ser_config(workflows: &[Vec<Step>]) -> String {
        let mut out = String::new();
        for (i, steps) in workflows.iter().enumerate() {
            out.push_str(&format!("workflow w{i} {{\n"));
            ser_steps(steps, &mut out);
            out.push_str("}\n");
        }
        out
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 2000, ..ProptestConfig::default() })]

        /// The lexer + parser never panic on bounded arbitrary input, and always
        /// terminate (the test returning is the termination witness).
        #[test]
        fn parser_never_panics_on_bounded_input(
            src in prop::string::string_regex(r"[ -~\n\t]{0,64}").expect("valid regex")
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
            prop_assert_eq!(cfg.workflows.len(), workflows.len());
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
            let src = format!("workflow w {{\nrun_agent coder {{\n{body}}}\n}}\n");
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
            // own line so its value is the lone `"b"`, not `"b" on_finish` as a list.
            let src = format!(
                "service s {{ trigger ticker {{\nsource \"b\"\non_finish {{\n{actions}}} }} }}\n"
            );
            let cfg = load(&src).expect("generated trigger config parses");
            let block = cfg.services[0]
                .trigger
                .settings
                .block("on_finish")
                .expect("on_finish is a block");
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
}
