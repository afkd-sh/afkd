//! Semantic validation over the merged (unvalidated) configuration.
//!
//! Runs after include resolution ([`crate::resolve`]) has spliced every file's
//! definitions into one [`RawConfig`]. It enforces the meaning-level rules the
//! grammar deliberately does not — top-level name uniqueness, rejection of a
//! repeated `worker`/`trigger` block, the "a service must have a trigger" rule,
//! and rejection of unrecognized block properties — and lowers the result into a
//! validated [`Config`]. [`validate`] reports the **first** fault it meets;
//! [`validate_collecting`] instead accumulates every fault it can trust, as the
//! `afkd validate` surface needs.
//!
//! Referential validation lives here too: [`resolve_step_refs`] resolves every
//! `run_workflow`/`run_agent`/`in_sandbox` name against the definitions and stamps
//! the canonical one back onto the step, so an unresolved name is a load fault and
//! the engine's namespace-blind lookups are handed names that already match.
//!
//! TODO(phase-2): the other half of ADR-0004's referential backlog — `break` outside
//! a `times` — is still deferred; not implemented in this slice.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::grammar::{RawInstances, RawMap, RawService};
use crate::keymap::lower_keymap;
use crate::model::{
    instance_base, instance_name, Agent, BindSetting, Config, EnvBinding, Guard, LifecycleAction,
    LifecycleTarget, PluginBlock, PoolSpec, Prompt, Queue, QueueRef, RunsDirSetting, Sandbox,
    Service, Step, TopSetting, Workflow, ENV_INSTANCE,
};
use crate::namespace::{
    first_unknown_prefix, fold_name, is_under, nearest_sibling, prefixes, scope_chain,
};
use crate::raw::{Located, RawConfig};
use crate::report::{Finding, LoadOutcome};
use crate::settings::{SettingsTree, SettingsValue};
use crate::warning::{ConfigWarning, ReservedNamespace, WideningAxis, WideningFs, WideningNetwork};

/// The inclusive upper bound on a service's `instances` copies (ADR-0047 decision
/// #6). Held as a named constant so raising the cap is a one-line bump; `0` and
/// anything above this are hard `InvalidInstances` faults. Referenced by
/// [`crate::error::ConfigError::InvalidInstances`]'s message/hint too.
///
/// Public because it is the ceiling of an `instances auto` pool as well, and the app's
/// pool controller must grow against **this** constant rather than a copy of it.
pub const MAX_INSTANCES: usize = 10;

/// The inclusive upper bound on a lane's `queue NAME { parallelism N }`. Held as a
/// named constant so raising the cap is a one-line bump; `0` and anything above this are
/// hard [`crate::error::ConfigError::InvalidQueueParallelism`] faults, whose message and
/// hint read it too.
///
/// Public because the engine's slot clamps against **this** constant rather than a copy
/// of it.
pub const MAX_QUEUE_PARALLELISM: usize = 32;

/// The default service icon when no `icon STRING` is written — 🔹 (U+1F539), a
/// single codepoint that is inherently emoji (no VS16) and unambiguously 2 cells.
/// Mirrored as `DEFAULT_ICON` in the tui layout (no shared low-level crate makes one
/// worth a dependency; the group 📜/📦 glyphs are likewise duplicated as literals).
pub(crate) const DEFAULT_ICON: &str = "🔹";

/// The inclusive upper bound on an explicit icon's measured display width. A value
/// wider than this is a hard `InvalidIcon` fault: the icon prefixes the name in the tui's
/// Service cell, so a sprawling icon would silently clip the name out of the visible
/// column. `8` comfortably admits the legal `"🧩🧩🧩"` (6 cells) with headroom for the
/// name. Referenced by [`crate::error::ConfigError::InvalidIcon`]'s hint too.
pub(crate) const MAX_ICON_WIDTH: usize = 8;

/// The inclusive upper bound on a `description`'s length, in **characters** (not display
/// cells). A longer value is a hard `InvalidDescription` fault. Derived from the render
/// budget: the info page's `About` band wraps to at most two rows of a ~100-cell body, so
/// a sentence past this is one the operator cannot read in full. Referenced by
/// [`crate::error::ConfigError::InvalidDescription`]'s hint too.
pub(crate) const MAX_DESCRIPTION_LEN: usize = 200;

/// The two env vars baked onto each expanded instance copy's `env` baseline
/// (ADR-0047 decision #5), following the `AFKD_*` naming convention. `AFKD_INSTANCE`
/// is the 0-based index matching the visible `.<i>` name suffix; `AFKD_INSTANCE_COUNT`
/// is the total count.
const ENV_INSTANCE_COUNT: &str = "AFKD_INSTANCE_COUNT";

/// The `@{run:scratch_dir}` run-context reference a sandbox names the per-run scratch
/// dir with — a legal-but-not-yet-a-path token the composer late-binds at spawn
/// (ADR-0011 §4.3, `afkd_config::bind_run_context`). Naming it is the ONLY way a
/// confined step reaches scratch; [`warn_unnamed_scratch_sandbox`] nudges a sandbox that
/// omits it. Built from the shared [`crate::env::CONTEXT_KEYS`] `scratch_dir` key so the
/// nudge and the binder cannot drift on the spelling.
fn scratch_dir_ref() -> String {
    format!("@{{run:{}}}", crate::env::CONTEXT_KEYS[0])
}

/// Validate the merged configuration and lower it into a [`Config`], returning it
/// paired with any non-fatal [`ConfigWarning`]s (currently deprecated `service`-key
/// spellings) the load raised.
///
/// Faults are reported in a fixed precedence — name uniqueness, then duplicate
/// `worker`/`trigger` blocks, then the service-trigger rule and sandbox-reference
/// resolution, then unknown properties — so a single deterministic fault surfaces
/// regardless of source order. Warnings ride only the success path: a fatal config
/// returns `Err` before they are lowered (they are non-fatal by construction).
pub(crate) fn validate(raw: RawConfig) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
    // The validate-surface-only nudges are dropped here, like `PausedQueue`: the run
    // path's warning stream stays as it was.
    let (cfg, errors, warnings, _nudges) = collect_semantic(raw);
    match errors.into_iter().next() {
        // The **first** fault in the fixed precedence — the run-path banner's single
        // error, byte-for-byte as before. `collect_semantic` now locates each fault
        // in its origin file, but the run path discards that (the banner never showed
        // a file), so the first finding's `error` is returned exactly as before.
        Some(first) => Err(first.error),
        None => match cfg {
            Some(cfg) => Ok((cfg, warnings)),
            // `collect_semantic` guarantees a lowered config whenever it produced no
            // errors, so this arm is unreachable — return an assertion rather than an
            // `unwrap`.
            None => unreachable!("a zero-error semantic pass always lowers a config"),
        },
    }
}

/// The **accumulating** semantic pass over the merged config: the same checks as
/// [`validate`], but each keeps walking after a fault so every independent semantic
/// error surfaces together (AC H). Only reached by the `validate` surface; the run
/// path and `doctor` keep [`validate`]'s first-`Err`. Each finding is already located
/// at its origin file — parse-phase faults by [`crate::resolve`], semantic-phase faults
/// by [`collect_semantic`] and the matrix checks below — so an `include`-sourced fault
/// carries the included file, not the root.
pub(crate) fn validate_collecting(raw: RawConfig) -> LoadOutcome {
    // The required/optional matrix (AC F) is enforced **on the validate surface**: a
    // service without a `run` body, an agent without `worker`, an empty `sandbox`. Run
    // first (borrowing `raw`) so `collect_semantic` can then consume it. Each iterates
    // a slice whose elements may come from different files, so the file is stamped
    // per-signal (`MissingBlock.file` / `Sandbox.file`), not one batch.
    let mut matrix_findings: Vec<Finding> = Vec::new();
    reject_missing_required_blocks(&raw.missing_required, &mut matrix_findings);
    reject_empty_sandboxes(&raw.sandboxes, &mut matrix_findings);
    // The empty-workflow **nudge** (a warning, not a fault) is likewise validate-surface
    // only, so the run path's warning stream is unchanged. The unnamed-scratch nudge
    // rides the same surface — a migration steer, not something to spam a daemon load —
    // and so does the paused-lane nudge, which reports a deliberate hold rather than a
    // mistake and would say the same thing on every daemon load and every reload. The
    // pool-on-a-narrow-lane nudge joins them, handed out of `collect_semantic` because
    // only that pass holds the resolved lanes.
    let mut matrix_warnings = collect_empty_workflow_warnings(&raw.workflows);
    warn_unnamed_scratch_sandbox(&raw.sandboxes, &mut matrix_warnings);
    warn_paused_queues(&raw.queues, &mut matrix_warnings);

    let (cfg, mut errors, mut warnings, nudges) = collect_semantic(raw);
    // Append the matrix faults after the core semantic ones (the card sorts findings
    // by `file:line` for display, so ordering here is not user-visible).
    errors.append(&mut matrix_findings);
    warnings.extend(matrix_warnings);
    warnings.extend(nudges);
    // The config lowers only when *no* fault — core or matrix — was raised.
    let cfg = if errors.is_empty() { cfg } else { None };
    LoadOutcome {
        config: cfg,
        errors,
        warnings,
        stopped_early: false,
        // The checked-file list belongs to the include walk, not the semantic pass:
        // this outcome is folded into the walk's, which supplies it.
        files: Vec::new(),
        // Likewise the include edges: the semantic pass follows no directive.
        includes: Vec::new(),
        imports: Vec::new(),
    }
}

/// The shared semantic core both surfaces drive: run every check in the fixed
/// precedence, **accumulating** each fault into one `Vec<ConfigError>` (checks keep
/// walking siblings after a hit) and gathering the non-fatal warnings. Returns the
/// lowered [`Config`] **iff** no error was raised, so [`validate`] can pick the first
/// fault and [`validate_collecting`] can carry them all. The precedence — name
/// uniqueness, duplicate blocks, relative work_dir, the trigger rule, unknown
/// properties, then the required-block/empty-sandbox matrix, then the body walks — is
/// the same order [`validate`] short-circuited in, so the first accumulated fault is
/// the one the run-path banner always reported (D2 precedence). The fourth vec holds the
/// nudges only [`validate_collecting`] surfaces; [`validate`] drops them.
fn collect_semantic(
    mut raw: RawConfig,
) -> (
    Option<Config>,
    Vec<Finding>,
    Vec<ConfigWarning>,
    Vec<ConfigWarning>,
) {
    let mut errors: Vec<Finding> = Vec::new();
    check_unique_names(&raw, &mut errors);
    // Namespaces are implicit, so nothing but this pass would notice two files spelling
    // one of them differently — and the fold would then merge them while the dashboard
    // drew two groups. Runs straight after `check_unique_names` because it yields to it.
    check_namespace_case(&raw, &mut errors);
    // Map names are their own namespace (a map is not a `DEFINITION_KIND`), so this
    // is map-vs-map only — a map may share a name with a service/const — and stays
    // separate from `check_unique_names`. `raw.maps` is only borrowed (never lowered
    // this slice), so ordering vs. `lower_services` is irrelevant (ADR-0061 §10).
    check_unique_map_names(&raw.maps, &mut errors);
    // Plugin names are their own namespace too, and for a sharper reason than a map's:
    // a plugin name names an installed *directory*, not a config definition, so
    // `service webui` beside `plugin webui` is not a collision. Plugin-vs-plugin only.
    check_unique_plugin_names(&raw.plugins, &mut errors);
    reject_duplicate_blocks(&raw.duplicate_blocks, &mut errors);
    // Capture each authored service's `instances` sizing keyed by name before
    // `lower_services` moves the vec: the lowered `Service` is deliberately
    // instance-ignorant (ADR-0047 decision #1, `pool` aside), so the operand can only be
    // read off the raw services here. Names are unique on the clean path where the
    // `Config` is actually built (a duplicate is a `check_unique_names` fault, and
    // expansion runs only when `errors.is_empty()`), so the last-write-wins collapse is
    // harmless.
    let instances: HashMap<String, RawInstances> = raw
        .services
        .iter()
        .map(|s| (s.name.clone(), s.instances))
        .collect();
    // The registry a lifecycle verb's `<name>` operand resolves against: the
    // **authored** `(name, namespace)` pairs, read here for the same reason as the
    // counts above — `lower_services` moves the vec. Authored, not lowered: a
    // triggerless service is dropped from the lowered list, and naming it would then
    // mint a spurious `UnknownService` on top of its own `ServiceWithoutTrigger`.
    // Authored, not expanded: `instances N` names its copies `foo.0`, `foo.1`, …
    // only on the clean path, and the operator writes against the name in the
    // config — which at run time addresses the whole family, every live
    // `foo.<index>` alike (ADR-0047 #8).
    // The namespace column feeds ADR-0072's qualified/local-first resolution.
    let service_registry: Vec<(String, String)> = raw
        .services
        .iter()
        .map(|s| (s.name.clone(), s.namespace.clone()))
        .collect();
    // The enclosing namespace of each service body, keyed by full name — the lowered
    // `Service` carries no `namespace` field (step 5 derives the group from it at
    // lowering rather than storing it), so a body's unqualified `in_sandbox`/lifecycle
    // refs read the owner's namespace from here. Captured off the raw services alongside
    // the registry above.
    let service_namespaces: HashMap<String, String> = raw
        .services
        .iter()
        .map(|s| (s.name.clone(), s.namespace.clone()))
        .collect();
    // Both must run over the raw services before `lower_services` consumes the vec:
    // the lowered `Service` drops the "was `work_dir` declared" signal (by design), so
    // the absoluteness rule can only distinguish a declared relative path from the
    // absent-key default `.` here; and the `instances` bounds fault must cite the one
    // authored block, not the N in-memory copies (decision #7).
    reject_relative_service_work_dir(&raw.services, &mut errors);
    reject_bad_instances(&raw.services, &mut errors);
    reject_bad_queue_parallelism(&raw.queues, &mut errors);
    // The names expansion will mint are reserved across the whole definition namespace,
    // checked here — pre-expansion, over the raw definitions — for the same reason
    // (decision #7): the fault cites the authored blocks that collide.
    reject_reserved_instance_names(&raw, &mut errors);
    // The line each service wrote its `queue` key on, keyed by name — captured off the
    // raw services for the same reason as the registry above (`lower_services` moves the
    // vec), so an unresolvable lane faults at the key the operator wrote rather than at
    // the service header. `sandbox` has no such line and reports `0`.
    let queue_lines: HashMap<String, usize> = raw
        .services
        .iter()
        .filter_map(|s| s.queue_line.map(|line| (s.name.clone(), line)))
        .collect();
    let mut services = lower_services(raw.services, &mut errors);
    reject_unknown_properties(&raw.unknown_props, &mut errors);
    reject_break_escaping_parallel(&raw.workflows, &services, &mut errors);
    // ADR-0015 §2: every `in_sandbox NAME` scoping step must name a defined top-level
    // sandbox — and the same for a `run_workflow`/`run_agent` name, resolved through
    // ADR-0072 §3's rules and stamped back onto the step so the namespace-blind engine
    // is handed a name that already matches. The registries are snapshotted first so
    // the pass can hold the workflow list mutably while resolving against it.
    let step_defs = StepDefs::new(&raw.workflows, &raw.agents, &raw.sandboxes, &raw.queues);
    resolve_step_refs(
        &mut raw.workflows,
        &mut services,
        &service_namespaces,
        &step_defs,
        &mut errors,
    );
    // ADR-0015 §4: every `read_only`/`read_write` path in a sandbox policy must be
    // absolute — a value-level check over the lowered config; no policy key is
    // otherwise interpreted (that is the `afkd-sandbox` algebra's job, ADR-0011 §6).
    reject_relative_sandbox_paths(&raw.sandboxes, &mut errors);
    // The service-level `queue NAME` lane: the same reference check, and — unlike
    // `sandbox` — the resolved canonical name is *kept*, stamped back onto the service.
    resolve_queue_refs(
        &mut services,
        &service_namespaces,
        &queue_lines,
        &raw.queues,
        &mut errors,
    );
    // Read off the resolved lanes, before `expand_instances` consumes `instances`.
    let nudges = warn_auto_pool_on_narrow_lane(&services, &instances, &raw.queues);
    // ADR-0052 §8: a lifecycle verb's semantic rules — an unknown service operand,
    // `afkd_start self`, and a `self` that asks to `wait` — plus the props this
    // release's fire-and-forget dispatch cannot honour.
    reject_bad_lifecycle_steps(
        &raw.workflows,
        &services,
        &service_namespaces,
        &service_registry,
        &mut errors,
    );
    // ADR-0052 §11: an `afkd_queue` step's width obeys the declaration's range rule,
    // cited at the step's own line. The lane it names resolved in `resolve_step_refs`
    // above, through the very registry the `queue` property uses.
    reject_bad_step_queue_width(&raw.workflows, &services, &mut errors);
    // ADR-0023: every `env`/`in_env` binding must use a well-formed variable name
    // and no block may bind one name twice. Checked over the service `env` baselines
    // and every reachable body (workflows + each service lifecycle list).
    reject_bad_env_bindings(&raw.workflows, &services, &mut errors);
    // ADR-0064 (as amended): a `@{run:KEY}` in a config-owned value must name a key legal
    // at that position — the late-bind set (`scratch_dir`/`name`) where a context ref
    // resolves, nothing anywhere else. Runs before `collapse_*` moves the top-level
    // directives (it borrows `raw.runs_dirs`/`binds`/`tops`).
    reject_illegal_run_refs(
        &raw.workflows,
        &services,
        &raw.sandboxes,
        &raw.runs_dirs,
        &raw.binds,
        &raw.tops,
        &mut errors,
    );
    let runs_dir = collapse_runs_dir(raw.runs_dirs, &mut errors);
    // Computed before `collapse_bind` moves `raw.binds` — the `Located` wrapper is where
    // the warning's source file comes from.
    let open_bind = collect_open_bind_warning(&raw.binds);
    let bind = collapse_bind(raw.binds, &mut errors);
    let top = collapse_top(raw.tops, &mut errors);

    // Warnings ride alongside: the sandbox-widening warnings, then the empty-workflow
    // nudges and the map-reserved shadow. On the first-`Err` path [`validate`] discards
    // them when any error was raised; on the collecting path they surface even beside
    // errors (a warnings-only config stays `✓`).
    let mut warnings: Vec<ConfigWarning> = Vec::new();
    warnings.extend(collect_sandbox_widening_warnings(
        &raw.workflows,
        &services,
        &service_namespaces,
        &raw.sandboxes,
    ));
    // ADR-0061 §5: a `map` named `env` shadows the environment namespace for
    // `@{env:key}` lookups — legal, but a footgun, so it warns (the record's only
    // warning). Static, off `raw.maps` (borrowed above by `check_unique_map_names`),
    // and pushed here so it rides both the run and `validate` paths — the operator
    // sees the shadow when running, not only under `afkd validate`.
    warnings.extend(collect_map_reserved_warnings(&raw.maps));
    // ADR-0060 §6 amendment: a `bind` that opted out of its password with `password none`
    // exposes an unauthenticated endpoint. Legal, but loud on every load — both the run
    // and `validate` paths — never only under `afkd validate`.
    warnings.extend(open_bind);

    // Lower every top-level `keys { … }` block onto the default keymap (keybindings
    // slice 1). Placed here deliberately: it pushes *both* `errors` (unknown
    // scope/action/token, sequence, within-block collision) and `warnings`
    // (cross-block key steal), so it must run after the `warnings` vec exists and
    // before the `errors.is_empty()` lower that drops the tree on the fault path.
    let keymap = lower_keymap(&raw.keys, &mut errors, &mut warnings);

    let cfg = if errors.is_empty() {
        // Unwrap the `Located` provenance the raw DTO carried for the fault locations:
        // the public `Config` holds the model types plain (`.item`) — a clean lower
        // needs no origin file.
        Some(Config {
            workflows: raw.workflows.into_iter().map(|l| l.item).collect(),
            // ADR-0047: the very last step on the clean-config path — each authored
            // service becomes N byte-identical copies. All prior validation ran over
            // the single authored block (decision #7); nothing downstream sees
            // `instances` (decision #1).
            services: expand_instances(services, &instances),
            agents: raw.agents.into_iter().map(|l| l.item).collect(),
            sandboxes: raw.sandboxes,
            queues: raw.queues,
            plugins: raw.plugins,
            // v1 runs a companion its `plugin` block names; only v2 runs every installed one.
            companions: Vec::new(),
            runs_dir,
            bind,
            top,
            keymap,
        })
    } else {
        None
    };
    (cfg, errors, warnings, nudges)
}

/// Wrap each accumulated [`ConfigError`] in `batch` as a [`Finding`] located in
/// `file`, extending `out`. The batch-wrap the body-walk dispatchers use: a deep
/// recursive `walk_*` helper pushes into a *local* `Vec<ConfigError>` under one
/// construct (a service body or workflow lives entirely in one file — an `include`
/// splices whole definitions), then that whole batch is stamped with the construct's
/// origin file in one shot, keeping the deep walkers' signatures file-free.
fn extend_located(out: &mut Vec<Finding>, file: &Path, batch: Vec<ConfigError>) {
    out.extend(batch.into_iter().map(|error| Finding {
        file: file.to_path_buf(),
        error,
    }));
}

/// The empty-workflow nudges for a config: one [`ConfigWarning::EmptyWorkflow`] per
/// zero-step workflow . A no-op, harmless — a
/// warning, never a fault, so a config that is warnings-only stays `✓ valid`. Located
/// at each workflow's own origin file (stamped through `include`s), so an empty workflow
/// pulled in from an included file points at that file, not the root.
fn collect_empty_workflow_warnings(workflows: &[Located<Workflow>]) -> Vec<ConfigWarning> {
    workflows
        .iter()
        .filter(|wf| wf.item.steps.is_empty())
        .map(|wf| ConfigWarning::EmptyWorkflow {
            name: wf.item.name.clone(),
            line: wf.item.line,
            file: wf.file.clone(),
        })
        .collect()
}

/// Collapse the encountered top-level `runs_dir` directives into the single
/// process-global setting: none ⇒ `None`, exactly one ⇒ that setting, two or more ⇒ a hard
/// [`ConfigError::DuplicateRunsDir`] naming the first two source lines. The run root
/// is a single global choice, so a second directive — in the same file or via an
/// `include` — is a mistake, not a silent override.
fn collapse_runs_dir(
    dirs: Vec<Located<RunsDirSetting>>,
    errors: &mut Vec<Finding>,
) -> Option<RunsDirSetting> {
    let mut iter = dirs.into_iter();
    let first = iter.next()?;
    if let Some(second) = iter.next() {
        errors.push(Finding {
            file: first.file.clone(),
            error: ConfigError::DuplicateRunsDir {
                first_line: first.item.line,
                second_line: second.item.line,
            },
        });
    }
    Some(first.item)
}

/// Collapse the encountered top-level `bind { … }` blocks into the single
/// process-global server bind (ADR-0060), mirroring [`collapse_runs_dir`]: none ⇒
/// `None`, exactly one ⇒ that setting, two or more ⇒ a hard
/// [`ConfigError::DuplicateBind`] naming the first two source lines. The server binds
/// one address, so a second block — in the same file or via an `include` — is a
/// mistake, not a silent override.
fn collapse_bind(
    binds: Vec<Located<BindSetting>>,
    errors: &mut Vec<Finding>,
) -> Option<BindSetting> {
    let mut iter = binds.into_iter();
    let first = iter.next()?;
    if let Some(second) = iter.next() {
        errors.push(Finding {
            file: first.file.clone(),
            error: ConfigError::DuplicateBind {
                first_line: first.item.line,
                second_line: second.item.line,
            },
        });
    }
    Some(first.item)
}

/// Collapse the encountered top-level `top { … }` blocks into the single client
/// endpoint (ADR-0060), the exact twin of [`collapse_bind`]: two or more ⇒ a
/// [`ConfigError::DuplicateTop`].
fn collapse_top(tops: Vec<Located<TopSetting>>, errors: &mut Vec<Finding>) -> Option<TopSetting> {
    let mut iter = tops.into_iter();
    let first = iter.next()?;
    if let Some(second) = iter.next() {
        errors.push(Finding {
            file: first.file.clone(),
            error: ConfigError::DuplicateTop {
                first_line: first.item.line,
                second_line: second.item.line,
            },
        });
    }
    Some(first.item)
}

/// Reject the first repeated single-instance core property — any service key
/// written twice in one service, or agent key twice in one agent, a scalar
/// (`work_dir`) as much as a block (`env`). The grammar reads past the duplicate
/// and records it rather than silently overwriting the first, so the fault is a
/// semantic one surfaced here.
fn reject_duplicate_blocks(
    duplicates: &[crate::grammar::DuplicateBlock],
    errors: &mut Vec<Finding>,
) {
    for dup in duplicates {
        errors.push(Finding {
            file: dup.file.clone(),
            error: ConfigError::DuplicateBlock {
                keyword: dup.keyword.to_string(),
                owner: dup.owner.to_string(),
                name: dup.name.clone(),
                first_line: dup.first_line,
                second_line: dup.second_line,
            },
        });
    }
}

/// Reject the first unrecognized block property, naming the key, its block, and
/// its line. Recorded by the grammar rather than rejected there: a typo'd key is
/// a semantic fault, not a syntactic one.
fn reject_unknown_properties(
    unknown: &[crate::grammar::UnknownProperty],
    errors: &mut Vec<Finding>,
) {
    for prop in unknown {
        errors.push(Finding {
            file: prop.file.clone(),
            error: ConfigError::UnknownProperty {
                key: prop.key.clone(),
                line: prop.line,
                context: prop.context.to_string(),
                suggestion: prop.suggestion.clone(),
            },
        });
    }
}

/// Turn each recorded [`MissingBlock`](crate::grammar::MissingBlock) signal (D1) into
/// a [`ConfigError::MissingRequiredBlock`]: a `service` without a `run` body, or an
/// `agent` without a `worker` block. Keyed on the parse-recorded "written"
/// signal, so an empty-but-written block records nothing and never runs here.
fn reject_missing_required_blocks(
    missing: &[crate::grammar::MissingBlock],
    errors: &mut Vec<Finding>,
) {
    for mb in missing {
        errors.push(Finding {
            file: mb.file.clone(),
            error: ConfigError::MissingRequiredBlock {
                owner: mb.owner.to_string(),
                name: mb.name.clone(),
                block: mb.block,
                line: mb.line,
            },
        });
    }
}

/// Reject each `sandbox` that declares no `network` **and** no `read_only`/`read_write`
/// paths . afkd sandboxes are fail-closed, so an
/// empty policy is the most restrictive — almost certainly an unfinished definition —
/// and its fix names the explicit `network none` deny form so a deliberate intent stays
/// expressible. Reads only presence of the three structural keys; no policy meaning is
/// interpreted (that is the `afkd-sandbox` algebra's job, ADR-0011 §6).
fn reject_empty_sandboxes(sandboxes: &[Sandbox], errors: &mut Vec<Finding>) {
    for sb in sandboxes {
        let states_a_policy =
            sb.policy.has("network") || sb.policy.has("read_only") || sb.policy.has("read_write");
        if !states_a_policy {
            errors.push(Finding {
                file: sb.file.clone(),
                error: ConfigError::EmptySandbox {
                    name: sb.name.clone(),
                    line: sb.line,
                },
            });
        }
    }
}

/// Reject two top-level definitions that share a name, naming the line of the
/// first definition and of the redefinition.
///
/// Names must be unique across all categories; definitions are checked in
/// encounter order within each category (workflows, then services, then agents,
/// then sandboxes) — the order the include walk spliced them in. A `sandbox`
/// name shares this one flat namespace, exactly like every other definition kind
/// (ADR-0008 §3).
fn check_unique_names(raw: &RawConfig, errors: &mut Vec<Finding>) {
    // ADR-0072 §3: names are keyed on `(namespace, bare)`, not the full literal — so a
    // namespaced `foo::x` (`("foo","x")`) and a quoted global `"foo::x"` (`("","foo::x")`)
    // no longer collide, while two `foo::x` still do. A no-op for every existing config
    // (all namespaces are `""`, so the key is `("", full)` = the full literal).
    //
    // Both halves of the key **fold** ([`fold_name`]): case is not part of a name's
    // identity, so `service Afkd::x` and `service afkd::x` are the same name and one of
    // them has to go — which is also what keeps `name_segment`'s case collapse
    // unreachable, since two names that would share a run dir cannot both load. The
    // value carries the first definition's **authored literal** beside its line, so the
    // fault can name both spellings rather than claim one name was written twice.
    let mut seen: HashMap<(String, String), (usize, &str)> = HashMap::new();
    for (name, namespace, line, file) in definition_names(raw) {
        let key = (fold_name(namespace), fold_name(bare_of(name, namespace)));
        if let Some(&(first_line, first_name)) = seen.get(&key) {
            errors.push(Finding {
                file: file.clone(),
                error: ConfigError::DuplicateDefinition {
                    // The diagnostic still reports the full literals the user wrote.
                    name: name.to_string(),
                    first_name: first_name.to_string(),
                    first_line,
                    second_line: line,
                },
            });
        } else {
            seen.insert(key, (line, name));
        }
    }
}

/// Reject two definitions that spell one **namespace** differently — `service Afkd::a`
/// beside `service afkd::b`, at any depth.
///
/// Namespaces are implicit: a namespace exists because a definition names it, so
/// nothing else would ever notice the disagreement. Folding the resolution comparisons
/// alone would let the two resolve as one namespace while the dashboard drew two groups
/// (a service's namespace is its tree bucket), so the fold needs this rejection to stay
/// a bijection. Every **prefix** of every definition's namespace is keyed folded, first
/// literal wins, and a later rung that folds equal but is spelled differently is the
/// fault — located at the later definition's file, naming both spellings and both lines.
///
/// It **yields** to [`check_unique_names`]: a definition that is itself a fold-duplicate
/// would otherwise raise two faults for one typo (`service Afkd::x` beside
/// `service afkd::x` collides on the name *and* on the namespace), so such a definition
/// is skipped here — and never recorded, so a genuinely different later definition under
/// `afkd::` is still blamed against the first spelling. The suppression cannot swallow a
/// fault: both passes walk [`definition_names`] in one order under one fold key, so a
/// definition skipped here is always reported there, and `DuplicateDefinition` names
/// both spellings and both lines too.
fn check_namespace_case(raw: &RawConfig, errors: &mut Vec<Finding>) {
    let mut canon: HashMap<String, (&str, usize)> = HashMap::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (name, namespace, line, file) in definition_names(raw) {
        if !seen.insert((fold_name(namespace), fold_name(bare_of(name, namespace)))) {
            continue;
        }
        // Shortest rung first, and the walk stops at the **first** disagreement: once
        // `a::B` and `a::b` are reported, every deeper rung differs as a string too, and
        // naming `a::B::c` beside it would be the same fault twice. Nothing below the
        // divergence is recorded either — those rungs hang off a namespace path this
        // definition does not agree on.
        for rung in prefixes(namespace) {
            match canon.entry(fold_name(rung)) {
                Entry::Vacant(slot) => {
                    slot.insert((rung, line));
                }
                Entry::Occupied(slot) => {
                    let &(first, first_line) = slot.get();
                    if first != rung {
                        errors.push(Finding {
                            file: file.clone(),
                            error: ConfigError::NamespaceCaseConflict {
                                namespace: rung.to_string(),
                                first: first.to_string(),
                                first_line,
                                line,
                            },
                        });
                        break;
                    }
                }
            }
        }
    }
}

/// Every top-level definition in the one flat name namespace, as
/// `(full literal, namespace, line, origin file)`, in include-walk encounter order:
/// workflows, then services, then agents, then sandboxes, then queues (ADR-0008 §3).
///
/// Shared by [`check_unique_names`] and [`reject_reserved_instance_names`] so the two
/// can never disagree on what a definition — or a name — is. Each construct carries its
/// own origin file (workflows/agents via `Located.file`, services via `RawService.file`,
/// sandboxes/queues via their own `file`), so a fault is located at the occurrence the
/// user edits, not at the root config.
fn definition_names(raw: &RawConfig) -> impl Iterator<Item = (&str, &str, usize, &PathBuf)> {
    raw.workflows
        .iter()
        .map(|w| {
            (
                w.item.name.as_str(),
                w.item.namespace.as_str(),
                w.item.line,
                &w.file,
            )
        })
        .chain(
            raw.services
                .iter()
                .map(|s| (s.name.as_str(), s.namespace.as_str(), s.line, &s.file)),
        )
        .chain(raw.agents.iter().map(|a| {
            (
                a.item.name.as_str(),
                a.item.namespace.as_str(),
                a.item.line,
                &a.file,
            )
        }))
        .chain(
            raw.sandboxes
                .iter()
                .map(|s| (s.name.as_str(), s.namespace.as_str(), s.line, &s.file)),
        )
        // Queues share the one definition namespace, so this buys both the repeated
        // `queue heavy` and the cross-kind `workflow heavy` + `queue heavy` collision.
        .chain(
            raw.queues
                .iter()
                .map(|q| (q.name.as_str(), q.namespace.as_str(), q.line, &q.file)),
        )
}

/// Reject two top-level `map` directives that bind the same name (ADR-0061 §10) —
/// in one file or across an `include`. Map names form their **own** namespace (a
/// map is not a `DEFINITION_KIND`), so this is map-vs-map only and does not fold
/// into [`check_unique_names`]: a map may share a name with a service or const.
/// The fault is located at the *repeat*'s file — the one the user edits — with the
/// first + repeat lines, mirroring `DuplicateConst`/`DuplicateRunsDir`.
fn check_unique_map_names(maps: &[Located<RawMap>], errors: &mut Vec<Finding>) {
    // ADR-0072 §3: keyed on `(namespace, bare)` like `check_unique_names`, so `foo::m`
    // and a bare `m` are distinct maps. A no-op for every existing config (all map
    // namespaces are `""`).
    // Keyed folded like `check_unique_names`, and for the same reason: a map name is a
    // name, so `map Repos` and `map repos` are one map. The value carries the first
    // `map`'s authored literal beside its line so the fault can name both spellings.
    let mut seen: HashMap<(String, String), (usize, &str)> = HashMap::new();
    for located in maps {
        let map = &located.item;
        let key = (
            fold_name(&map.namespace),
            fold_name(bare_of(&map.name, &map.namespace)),
        );
        if let Some(&(first_line, first_name)) = seen.get(&key) {
            errors.push(Finding {
                file: located.file.clone(),
                error: ConfigError::DuplicateMap {
                    name: map.name.clone(),
                    first_name: first_name.to_string(),
                    first_line,
                    second_line: map.line,
                },
            });
        } else {
            seen.insert(key, (map.line, map.name.as_str()));
        }
    }
}

/// Reject two `plugin NAME { … }` blocks configuring the same installed plugin
/// (ADR-0082 §1) — in one file or across an `include`. Plugin names form their **own**
/// namespace, so this is plugin-vs-plugin only and does not fold into
/// [`check_unique_names`]: a companion may share its name with a service that watches
/// it. The fault is located at the *repeat*'s file — the one the user edits — with the
/// first + repeat lines, mirroring [`check_unique_map_names`].
fn check_unique_plugin_names(plugins: &[PluginBlock], errors: &mut Vec<Finding>) {
    // Keyed **byte-exact**, unlike every other name pass: a plugin name *is* a directory
    // name (discovery refuses a manifest whose `name` differs from its directory by a
    // byte), so `plugin WebUI` and `plugin webui` name two different installed plugins
    // and each gets its own `UnknownPlugin` rather than fusing into one duplicate.
    let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
    for block in plugins {
        let key = (
            block.namespace.as_str(),
            bare_of(&block.name, &block.namespace),
        );
        if let Some(&first_line) = seen.get(&key) {
            errors.push(Finding {
                file: block.file.clone(),
                error: ConfigError::DuplicateDefinition {
                    name: block.name.clone(),
                    // Byte-exact keying means the two spellings are always equal, so the
                    // fault always carries one spelling and never renders the
                    // "also spelled" tail.
                    first_name: block.name.clone(),
                    first_line,
                    second_line: block.line,
                },
            });
        } else {
            seen.insert(key, block.line);
        }
    }
}

/// Collect one [`ConfigWarning::MapNamedReserved`] per top-level `map` named after a
/// reserved namespace — `env` (ADR-0061 §5) or `run` (ADR-0064). Either `map` is
/// legal but shadows its `@{…}` namespace, so it warns — the record's one warning,
/// one rule for both. Static and config-only: located at the `map` block line, in
/// its source file, never touching the environment or the run (those are the const
/// pass's / the vendor's concern; this only nudges).
fn collect_map_reserved_warnings(maps: &[Located<RawMap>]) -> Vec<ConfigWarning> {
    maps.iter()
        .filter_map(|located| {
            // A map's *name* folds, so a global `map ENV` shadows `@{env:…}` exactly as
            // `map env` does — the warning has to fold with it or it would go silent on
            // the very spelling the fold newly lets shadow. The `env:`/`run:` *forms* in
            // a reference are keywords and stay byte-exact (ADR-0072 §1), so `@{ENV:X}`
            // is still not an environment lookup.
            let namespace = match fold_name(&located.item.name).as_str() {
                "env" => ReservedNamespace::Env,
                "run" => ReservedNamespace::Run,
                _ => return None,
            };
            Some(ConfigWarning::MapNamedReserved {
                namespace,
                line: located.item.line,
                file: located.file.clone(),
            })
        })
        .collect()
}

/// The open-TCP-endpoint nudge (ADR-0060 §6 amendment): a `bind { … }` whose body
/// carried the bare-word `password none` binds unauthenticated, which is legal and
/// deliberate but must never be silent. Static and config-only — it reads the
/// parse-time flag and nothing else, parsing no address and probing no environment.
///
/// Inspects `binds.first()` and nothing else, matching [`collapse_bind`]: a second
/// block is already a hard `DuplicateBind` and the daemon never binds it, so warning
/// about it would name an endpoint that will not exist.
fn collect_open_bind_warning(binds: &[Located<BindSetting>]) -> Option<ConfigWarning> {
    let located = binds.first()?;
    located
        .item
        .password_none
        .then(|| ConfigWarning::UnauthenticatedBind {
            line: located.item.line,
            file: located.file.clone(),
        })
}

/// Lower each parsed service into a validated [`Service`], enforcing that every
/// service declares a trigger. The optional whole-service `sandbox NAME` property
/// (ADR-0015 §2, strict sugar over an outermost `in_sandbox`) is carried through;
/// its name resolution — like an `in_sandbox` step's — is checked separately by
/// [`resolve_step_refs`].
fn lower_services(
    raw: Vec<crate::grammar::RawService>,
    errors: &mut Vec<Finding>,
) -> Vec<Located<Service>> {
    let mut services = Vec::with_capacity(raw.len());
    for svc in raw {
        // Best-effort: a triggerless service records the fault and is skipped (the
        // subsequent body walks have nothing trustworthy to check on it), so every
        // service that *can* lower still surfaces its own faults. The fault is located
        // at the service's own origin file (stamped through `include`s).
        let Some(trigger) = svc.trigger else {
            errors.push(Finding {
                file: svc.file.clone(),
                error: ConfigError::ServiceWithoutTrigger {
                    name: svc.name,
                    line: svc.line,
                },
            });
            continue;
        };
        // The dashboard group *is* the service's namespace (ADR-0072 step 6 removed the
        // `group` key). A namespaced service (`service ops::backup`) groups under its
        // namespace `ops`; a bare, non-namespaced service carries the empty namespace,
        // which renders at the top level as a peer of the group headers, in no bucket
        // (ADR-0066 peer-row render). Read `svc.namespace` immutably here, before
        // `svc.name` is moved into the `Located` wrapper below.
        let group = svc.namespace.clone();
        // Default the icon to 🔹 when the service names none; an explicit `icon STRING`
        // wins verbatim but is checked for the layout-hostile shapes (control chars,
        // zero-width, wider than the cap) with the fault located at the service's origin
        // file. Read `svc.file` immutably before it is moved into the `Located` wrapper.
        let icon = match svc.icon {
            Some(value) => {
                if let Some(fault) = icon_fault(&value) {
                    errors.push(Finding {
                        file: svc.file.clone(),
                        error: ConfigError::InvalidIcon {
                            value: value.clone(),
                            fault,
                            line: svc.line,
                        },
                    });
                }
                value
            }
            None => DEFAULT_ICON.to_string(),
        };
        // The service's own sentence, empty when it names none (the info page then draws
        // no `About` band). An explicit `description STRING` is carried verbatim but
        // checked for the band-hostile shapes (control chars, empty/whitespace-only,
        // past the character cap), located at the service's origin file like the icon.
        let description = match svc.description {
            Some(value) => {
                if let Some(fault) = description_fault(&value) {
                    errors.push(Finding {
                        file: svc.file.clone(),
                        error: ConfigError::InvalidDescription {
                            value: value.clone(),
                            fault,
                            line: svc.line,
                        },
                    });
                }
                value
            }
            None => String::new(),
        };
        // Carry the service's origin file forward on the `Located` wrapper so the
        // body-walk dispatchers can batch-wrap a service-body fault with it (the public
        // `Service` deliberately gains no `file`).
        services.push(Located {
            file: svc.file,
            // Carry the merged order forward for meaning's sake; validate runs after the
            // const pass, so nothing downstream reads it.
            order: svc.order,
            item: Service {
                name: svc.name,
                line: svc.line,
                root: svc.root,
                trigger,
                autostart: svc.autostart,
                persist_runs: svc.persist_runs,
                stop_on_error: svc.stop_on_error,
                env: svc.env,
                sandbox: svc.sandbox,
                // The lane reference is fused here — the name as written plus the level
                // the bag named — and `resolve_queue_refs` stamps the canonical
                // qualified name over the name once the declarations are known. The
                // level is settled at parse and never resolved against anything.
                queue: svc.queue.map(|name| QueueRef {
                    name,
                    priority: svc.queue_priority,
                }),
                init: svc.init,
                on_trigger: svc.on_trigger,
                cleanup: svc.cleanup,
                // v1 spells no trigger hook slot (lang-v2 §13.8 is v2's).
                hooks: Vec::new(),
                group,
                icon,
                description,
                // Stamped by `expand_instances`, the only place that reads the authored
                // `instances` operand (ADR-0047 decision #1: nothing here knows it).
                pool: None,
            },
        });
    }
    services
}

/// Judge an **explicit** service icon against the three layout-safety rules, returning
/// the first [`IconFault`] it breaks (or `None` when it is renderable). A control char
/// (newline/tab/NUL/C0/C1) is rejected first; then a value measuring zero display cells
/// (empty or zero-width-only); then one wider than [`MAX_ICON_WIDTH`]. Width is measured
/// with the pinned `unicode-width`, the same crate the layout budgets the Service column
/// with, so `⚙️` (U+2699 w1 + U+FE0F w0) and ZWJ families pass while a lone U+FE0F is a
/// `ZeroWidth`. The default 🔹 never reaches here.
fn icon_fault(value: &str) -> Option<crate::error::IconFault> {
    use crate::error::IconFault;
    use unicode_width::UnicodeWidthStr;

    if value.chars().any(char::is_control) {
        return Some(IconFault::ControlChar);
    }
    let width = UnicodeWidthStr::width(value);
    if width == 0 {
        return Some(IconFault::ZeroWidth);
    }
    if width > MAX_ICON_WIDTH {
        return Some(IconFault::TooWide);
    }
    None
}

/// Judge an **explicit** service description against the three band-safety rules,
/// returning the first [`DescriptionFault`] it breaks (or `None` when it renders). The
/// order mirrors [`icon_fault`]: a control char first (newline and tab included — the
/// band is one wrapped sentence, not a document), so the emptiness check only ever sees
/// spaces; then an empty or whitespace-only value (a value that renders nothing is a
/// mistake worth naming, not a silent no-op); then one past [`MAX_DESCRIPTION_LEN`]
/// **characters** — the cap is a character count, not a display width, so a CJK sentence
/// is admitted up to the same number of words as an ASCII one.
///
/// [`DescriptionFault`]: crate::error::DescriptionFault
fn description_fault(value: &str) -> Option<crate::error::DescriptionFault> {
    use crate::error::DescriptionFault;

    if value.chars().any(char::is_control) {
        return Some(DescriptionFault::ControlChar);
    }
    if value.trim().is_empty() {
        return Some(DescriptionFault::Empty);
    }
    if value.chars().count() > MAX_DESCRIPTION_LEN {
        return Some(DescriptionFault::TooLong);
    }
    None
}

/// The outcome of resolving a reference against a kind's definition registry
/// (ADR-0072 §3). `Found` carries the matched **full literal** so a unit test can
/// prove *which* def won under local-first (the whole-config load only pass/fails).
#[derive(Debug, PartialEq, Eq)]
enum NameResolution {
    /// The reference resolved to the definition with this full literal name.
    Found(String),
    /// The namespace is known (or the ref is unqualified) but names no definition.
    UnknownName,
    /// A qualified `ns::name` whose `ns` names no definition at all.
    UnknownNamespace { namespace: String, name: String },
}

/// The bare (namespace-stripped) form of a def's full literal: the literal minus its
/// `"{ns}::"` prefix, or the whole literal when `ns` is empty (a bare or quoted def).
fn bare_of<'a>(full: &'a str, ns: &str) -> &'a str {
    if ns.is_empty() {
        full
    } else {
        full.strip_prefix(ns)
            .and_then(|rest| rest.strip_prefix("::"))
            .unwrap_or(full)
    }
}

/// Resolve `reference` against `defs` (each `(full-literal, namespace)`) from inside
/// a definition whose namespace is `enclosing_ns` (`""` at global scope), per the one
/// resolution rule ADR-0073 §2 fixed.
///
/// A **qualified** `ns::bare` reference resolves to the exact def with that full
/// literal in namespace `ns` — no fallback, at any depth (§2: a qualified reference
/// is absolute). The namespace is everything before the **last** `::`. If some prefix
/// of `ns` names no node — no def sits at it or beneath it — that **first unresolvable
/// prefix** is the unknown namespace (ADR-0073 §3); if every prefix is a real node but
/// no def has this full literal, the name is unknown.
///
/// An **unqualified** reference **walks outward**: it matches a def by bare name in
/// the enclosing namespace, then in each shorter enclosing prefix, and finally a
/// global (empty-namespace) def by full literal — [`scope_chain`], the same walk
/// `consts::local_first` folds. It never yields `UnknownNamespace` — an unqualified
/// name names no namespace. A quoted def carries an empty namespace, so it can only
/// be reached by an unqualified reference (§9), never a qualified one.
///
/// Every comparison **folds** ([`fold_name`]): case is not part of a name's identity,
/// so `run_agent afkd::coder` resolves a declared `agent Afkd::Coder`. `Found` still
/// carries the **declared literal**, which is what `resolve_step_refs` stamps back onto
/// the step — so the engine's byte-exact `find` keeps working and needs no fold of its
/// own.
fn resolve_name(reference: &str, enclosing_ns: &str, defs: &[(&str, &str)]) -> NameResolution {
    // Folded once per call rather than once per comparison: `defs` is a small per-call
    // slice, but the walk below sweeps it a rung at a time.
    let folded: Vec<(String, String)> = defs
        .iter()
        .map(|(full, def_ns)| (fold_name(full), fold_name(def_ns)))
        .collect();
    let reference_fold = fold_name(reference);
    if let Some((ns, bare)) = reference.rsplit_once("::") {
        let ns_fold = fold_name(ns);
        if let Some(index) = folded
            .iter()
            .position(|(full, def_ns)| *def_ns == ns_fold && *full == reference_fold)
        {
            return NameResolution::Found(defs[index].0.to_string());
        }
        // `defs` is a small per-call slice, so the node oracle is a linear `is_under`
        // scan here where `consts.rs` can afford a prefix-closed set. A def sitting
        // exactly in `ns` makes every prefix of `ns` a node, so the old
        // "some def is in `ns`" hit is subsumed by the `None` arm.
        if let Some(bad) =
            first_unknown_prefix(ns, |p| defs.iter().any(|(_, def_ns)| is_under(def_ns, p)))
        {
            return NameResolution::UnknownNamespace {
                namespace: bad.to_string(),
                name: bare.to_string(),
            };
        }
        return NameResolution::UnknownName;
    }
    // The outward walk: the nearest enclosing namespace holding the bare name wins,
    // out to the global rung (where `bare_of(full, "")` is the full literal, so the
    // last rung *is* the old global fallback).
    for rung in scope_chain(enclosing_ns) {
        let rung = fold_name(rung);
        if let Some(index) = folded
            .iter()
            .position(|(full, def_ns)| *def_ns == rung && bare_of(full, def_ns) == reference_fold)
        {
            return NameResolution::Found(defs[index].0.to_string());
        }
    }
    NameResolution::UnknownName
}

/// The kind of top-level definition a step reference resolves against — the one axis
/// [`resolve_step_refs`]'s walk varies on. Names the registry judged, the
/// `UnknownNamespace` kind word, and which fault an unresolved name mints.
#[derive(Clone, Copy)]
enum RefKind {
    /// `run_workflow NAME`, against the top-level `workflow` definitions.
    Workflow,
    /// `run_agent NAME`, against the top-level `agent` definitions.
    Agent,
    /// `in_sandbox NAME` and the service `sandbox NAME` property, against the
    /// top-level `sandbox` definitions.
    Sandbox,
    /// `afkd_queue NAME { … }` (ADR-0052 §11), against the top-level `queue`
    /// declarations — the same registry the service `queue NAME` property resolves
    /// against in [`resolve_queue_refs`], so a step and a property naming the same lane
    /// hear the same fault and land on the same slot.
    Queue,
}

impl RefKind {
    /// The registry word a kind-scoped [`ConfigError::UnknownNamespace`] names.
    fn word(self) -> &'static str {
        match self {
            RefKind::Workflow => "workflow",
            RefKind::Agent => "agent",
            RefKind::Sandbox => "sandbox",
            RefKind::Queue => "queue",
        }
    }
}

/// The definition registries a step reference resolves against: the
/// `(full-literal, namespace)` pairs of every top-level `workflow`, `agent`,
/// `sandbox` and `queue`, plus each sandbox's declaration line.
///
/// Owned rather than borrowed so the resolve-and-stamp walk can hold the workflow list
/// **mutably** while resolving against it — the same clone-a-registry-up-front trade
/// `service_registry` and `service_namespaces` make in [`collect_semantic`].
struct StepDefs {
    workflows: Vec<(String, String)>,
    agents: Vec<(String, String)>,
    sandboxes: Vec<(String, String)>,
    queues: Vec<(String, String)>,
    /// Each sandbox's declaration line, keyed by full literal — the line an
    /// [`ConfigError::UnknownSandbox`] falls back to. No such fallback exists for the
    /// other kinds (a workflow/agent fault always reports `0`, and an `afkd_queue`
    /// fault is re-lined onto the step by its caller).
    sandbox_lines: HashMap<String, usize>,
}

impl StepDefs {
    /// Snapshot the definition registries off the merged config.
    fn new(
        workflows: &[Located<Workflow>],
        agents: &[Located<Agent>],
        sandboxes: &[Sandbox],
        queues: &[Queue],
    ) -> Self {
        StepDefs {
            workflows: workflows
                .iter()
                .map(|w| (w.item.name.clone(), w.item.namespace.clone()))
                .collect(),
            agents: agents
                .iter()
                .map(|a| (a.item.name.clone(), a.item.namespace.clone()))
                .collect(),
            sandboxes: sandboxes
                .iter()
                .map(|s| (s.name.clone(), s.namespace.clone()))
                .collect(),
            queues: queues
                .iter()
                .map(|q| (q.name.clone(), q.namespace.clone()))
                .collect(),
            sandbox_lines: sandboxes.iter().map(|s| (s.name.clone(), s.line)).collect(),
        }
    }

    /// The `(full-literal, namespace)` pairs of one kind.
    fn of(&self, kind: RefKind) -> &[(String, String)] {
        match kind {
            RefKind::Workflow => &self.workflows,
            RefKind::Agent => &self.agents,
            RefKind::Sandbox => &self.sandboxes,
            RefKind::Queue => &self.queues,
        }
    }

    /// Resolve `reference` of `kind` from inside a definition whose namespace is
    /// `enclosing_ns`, yielding the **canonical qualified name** on a hit and the
    /// kind's fault on a miss (ADR-0072 §3, via the shared [`resolve_name`]).
    ///
    /// A name unresolved in a known namespace is the kind's own `Unknown*` fault with a
    /// "did you mean …?" over the defined full literals; a qualified reference whose
    /// namespace names no definition **of this kind** is the shared kind-scoped
    /// `UnknownNamespace`. Every fault reports line `0` — a step carries no line of its
    /// own — except the `UnknownSandbox` name-match fallback, kept verbatim.
    fn resolve(
        &self,
        kind: RefKind,
        reference: &str,
        enclosing_ns: &str,
    ) -> Result<String, ConfigError> {
        let defs = self.of(kind);
        let pairs: Vec<(&str, &str)> = defs
            .iter()
            .map(|(name, ns)| (name.as_str(), ns.as_str()))
            .collect();
        match resolve_name(reference, enclosing_ns, &pairs) {
            NameResolution::Found(resolved) => Ok(resolved),
            NameResolution::UnknownName => {
                let names: Vec<&str> = defs.iter().map(|(name, _)| name.as_str()).collect();
                let suggestion = crate::suggest::nearest(reference, &names);
                let name = reference.to_string();
                Err(match kind {
                    RefKind::Workflow => ConfigError::UnknownWorkflow {
                        name,
                        line: 0,
                        suggestion,
                    },
                    RefKind::Agent => ConfigError::UnknownAgent {
                        name,
                        line: 0,
                        suggestion,
                    },
                    // A `sandbox`/`in_sandbox` reference carries no line of its own; the
                    // diagnostic's line is the policy def's, surfaced via the name match
                    // (0 when the name is undefined).
                    RefKind::Sandbox => ConfigError::UnknownSandbox {
                        line: self.sandbox_lines.get(reference).copied().unwrap_or(0),
                        name,
                        suggestion,
                    },
                    // The `queue NAME` property's own fault, so an unreachable lane
                    // reads identically whether a service declared it or a step set its
                    // width. Line `0` here, re-lined onto the `afkd_queue` keyword by
                    // [`walk_and_resolve_step_refs`] — the step does carry a line.
                    RefKind::Queue => ConfigError::UnknownQueue {
                        name,
                        line: 0,
                        suggestion,
                    },
                })
            }
            NameResolution::UnknownNamespace {
                namespace,
                name: bare,
            } => {
                let suggestion =
                    nearest_sibling(&namespace, defs.iter().map(|(_, ns)| ns.as_str()));
                Err(ConfigError::UnknownNamespace {
                    kind: kind.word(),
                    name: bare,
                    namespace,
                    // Like the name faults above, a reference carries no line of its own.
                    line: 0,
                    suggestion,
                })
            }
        }
    }
}

/// Resolve every `run_workflow`/`run_agent`/`in_sandbox` step name — and each
/// service's whole-service `sandbox NAME` property — against the definitions, and
/// **stamp the canonical qualified name back onto the reference** (ADR-0072 §3).
///
/// One rule for all three kinds: the name resolves local-first from the **defining**
/// namespace (a `workflow foo::helper`'s `run_agent coder` resolves against `foo`
/// whichever service invokes it — resolution is lexical), then outward to global, and
/// a name that resolves nowhere is a hard load fault.
///
/// Stamping is the half the engine depends on: `interp`'s lookups are literal
/// `find(|x| &x.name == name)` string matches and namespace-blind by design
/// (ADR-0072's rule must not leak into that crate), the app's `sandbox_registry` is
/// keyed on the qualified definition name, and `doctor`'s readiness probe walks the
/// same registry. Handing all three the canonical name is what makes a bare local
/// reference reachable at run time instead of a first-run crash — the same settlement
/// [`resolve_queue_refs`] made for the `queue` lane.
///
/// A batch per definition, file-stamped by [`extend_located`], in the order every other
/// body walk uses: each workflow, then per service the `sandbox` property, `init`,
/// `on_trigger`, `cleanup`.
fn resolve_step_refs(
    workflows: &mut [Located<Workflow>],
    services: &mut [Located<Service>],
    service_namespaces: &HashMap<String, String>,
    defs: &StepDefs,
    errors: &mut Vec<Finding>,
) {
    for wf in workflows {
        // A workflow's unqualified refs are local-first to its own namespace; cloned
        // because the walk borrows the very steps it is read beside.
        let enclosing_ns = wf.item.namespace.clone();
        let mut batch = Vec::new();
        walk_and_resolve_step_refs(&mut wf.item.steps, &enclosing_ns, defs, &mut batch);
        extend_located(errors, &wf.file, batch);
    }
    for svc in services {
        // The lowered `Service` has no namespace field; read the owner's namespace
        // captured off the raw services (`""` if somehow absent — a global scope).
        let enclosing_ns = service_namespaces
            .get(&svc.item.name)
            .map_or("", String::as_str)
            .to_string();
        let mut batch = Vec::new();
        // The whole-service `sandbox NAME` property resolves against a defined
        // top-level sandbox exactly as an `in_sandbox` step does (it *is* sugar over
        // one — `wrap_service_sandbox` lowers it into one at spawn), so it resolves and
        // stamps the same way. Written in the service block, so it is located at the
        // service's origin file like the body faults. Checked before the body walk so
        // the property and the step share one fault class.
        if let Some(reference) = svc.item.sandbox.as_deref() {
            match defs.resolve(RefKind::Sandbox, reference, &enclosing_ns) {
                Ok(resolved) => svc.item.sandbox = Some(resolved),
                Err(error) => batch.push(error),
            }
        }
        walk_and_resolve_step_refs(&mut svc.item.init, &enclosing_ns, defs, &mut batch);
        walk_and_resolve_step_refs(&mut svc.item.on_trigger, &enclosing_ns, defs, &mut batch);
        walk_and_resolve_step_refs(&mut svc.item.cleanup, &enclosing_ns, defs, &mut batch);
        extend_located(errors, &svc.file, batch);
    }
}

/// Resolve every service's `queue NAME` property against the declared queues and
/// **stamp the resolved name back onto the service** (ADR-0072 §3).
///
/// The reference half is [`StepDefs::resolve`] respelled: an unresolved name
/// in a known namespace is an `UnknownQueue` with a did-you-mean hint, and a qualified
/// reference whose namespace names no queue is the shared kind-scoped
/// `UnknownNamespace`. Two deliberate differences from `sandbox`:
///
/// - The fault carries the **`queue` key's own line** (`queue_lines`), so it points at
///   what the operator wrote instead of at `0`.
/// - The `queue` name is the one reference that is *not* a step, so it stays here
///   rather than folding into [`resolve_step_refs`] — but it stamps for the same
///   reason: the canonical qualified name is written onto [`QueueRef::name`], so a bare
///   cross-namespace reference and its qualified spelling become the same string. The
///   app keys its slot registry on that literal, so without this the two would land on
///   different lanes at run time.
fn resolve_queue_refs(
    services: &mut [Located<Service>],
    service_namespaces: &HashMap<String, String>,
    queue_lines: &HashMap<String, usize>,
    queues: &[Queue],
    errors: &mut Vec<Finding>,
) {
    let defs: Vec<(&str, &str)> = queues
        .iter()
        .map(|q| (q.name.as_str(), q.namespace.as_str()))
        .collect();
    for svc in services {
        let Some(reference) = svc.item.queue.as_ref().map(|q| q.name.clone()) else {
            continue;
        };
        // The lowered `Service` has no namespace field; read the owner's namespace
        // captured off the raw services (`""` if somehow absent — a global scope).
        let enclosing_ns = service_namespaces
            .get(&svc.item.name)
            .map_or("", String::as_str);
        // The `queue` key is what produced the reference, so its line is always
        // recorded; the fallback is unreachable defensive cover.
        let line = queue_lines.get(&svc.item.name).copied().unwrap_or(0);
        let error = match resolve_name(&reference, enclosing_ns, &defs) {
            NameResolution::Found(resolved) => {
                // Only the name is stamped; the level the operator wrote rides through
                // resolution untouched.
                if let Some(lane) = svc.item.queue.as_mut() {
                    lane.name = resolved;
                }
                continue;
            }
            NameResolution::UnknownName => {
                let names: Vec<&str> = queues.iter().map(|q| q.name.as_str()).collect();
                ConfigError::UnknownQueue {
                    suggestion: crate::suggest::nearest(&reference, &names),
                    name: reference,
                    line,
                }
            }
            NameResolution::UnknownNamespace {
                namespace,
                name: bare,
            } => {
                let suggestion =
                    nearest_sibling(&namespace, queues.iter().map(|q| q.namespace.as_str()));
                ConfigError::UnknownNamespace {
                    kind: "queue",
                    name: bare,
                    namespace,
                    line,
                    suggestion,
                }
            }
        };
        errors.push(Finding {
            file: svc.file.clone(),
            error,
        });
    }
}

/// Walk `steps`, resolving and stamping every reference-bearing step against
/// `enclosing_ns` (ADR-0072 §3) and recording each name that resolves nowhere.
/// Recurses into every body-bearing step and keeps walking after a fault, so one pass
/// reports every unresolved reference in the definition.
///
/// `enclosing_ns` is carried down **unchanged** through nesting: a step's defining
/// namespace is the enclosing definition's, never the invoking one.
///
/// A guard's leaves are deliberately not walked: [`crate::grammar::COMMAND_KEYWORDS`]
/// admits only the seven filesystem/command steps there, none of which carries a
/// reference (the `walk_steps_for_run_refs` guard arm exists because `run_cmd` does
/// carry an operand).
fn walk_and_resolve_step_refs(
    steps: &mut [Step],
    enclosing_ns: &str,
    defs: &StepDefs,
    errors: &mut Vec<ConfigError>,
) {
    for step in steps {
        match step {
            Step::RunWorkflow { name } => {
                resolve_and_stamp(RefKind::Workflow, name, enclosing_ns, defs, errors)
            }
            Step::RunAgent { name, .. } => {
                resolve_and_stamp(RefKind::Agent, name, enclosing_ns, defs, errors)
            }
            Step::InSandbox { name, body } => {
                resolve_and_stamp(RefKind::Sandbox, name, enclosing_ns, defs, errors);
                walk_and_resolve_step_refs(body, enclosing_ns, defs, errors);
            }
            // The lane an `afkd_queue` step sets resolves — and stamps — exactly as the
            // service `queue NAME` property's does (ADR-0052 §11): same registry, same
            // local-first rule, same `UnknownQueue` fault with the nearest declared lane,
            // and the canonical name written back because the app keys its slot registry
            // on that literal. The one difference is the line: a step has one of its own,
            // so the fault is re-lined off the `0` [`StepDefs::resolve`] reports.
            Step::AfkdQueue { queue, line, .. } => {
                let before = errors.len();
                resolve_and_stamp(RefKind::Queue, queue, enclosing_ns, defs, errors);
                for error in &mut errors[before..] {
                    at_line(error, *line);
                }
            }
            Step::If {
                body, else_body, ..
            } => {
                walk_and_resolve_step_refs(body, enclosing_ns, defs, errors);
                walk_and_resolve_step_refs(else_body, enclosing_ns, defs, errors);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body }
            // Dead post-expansion — `foreach` is unrolled by [`crate::resolve`] before
            // this pass — but walked anyway rather than crashing on a shape that
            // somehow survived, exactly as the other body walks do.
            | Step::ForEach { body, .. } => {
                walk_and_resolve_step_refs(body, enclosing_ns, defs, errors)
            }
            _ => {}
        }
    }
}

/// Resolve one step reference and write the canonical name back onto it, or record the
/// fault. An unresolved name is left exactly as written — nothing downstream reads a
/// step on the fault path, so a half-resolved name would only ever mislead a reader of
/// the diagnostic.
fn resolve_and_stamp(
    kind: RefKind,
    name: &mut String,
    enclosing_ns: &str,
    defs: &StepDefs,
    errors: &mut Vec<ConfigError>,
) {
    match defs.resolve(kind, name, enclosing_ns) {
        Ok(resolved) => *name = resolved,
        Err(error) => errors.push(error),
    }
}

/// Re-stamp a reference fault onto the line the step was written on.
///
/// [`StepDefs::resolve`] reports `0` because most references carry no line of their own;
/// an `afkd_queue` step does, so its two possible faults are moved onto it — the choice
/// [`resolve_queue_refs`] makes in citing the `queue` key rather than the service header.
/// Only those two arms are touched: nothing else can come back from a `RefKind::Queue`
/// resolve, and silently re-lining a fault this walk did not mint would be a lie.
fn at_line(error: &mut ConfigError, line: usize) {
    match error {
        ConfigError::UnknownQueue { line: at, .. }
        | ConfigError::UnknownNamespace { line: at, .. } => *at = line,
        _ => {}
    }
}

/// Reject every per-service lifecycle step that breaks one of ADR-0052 §8's
/// semantic rules.
///
/// Registry-aware, so it lives here rather than in the grammar: the operand names a
/// service, and the authored names are known only after the whole include graph has
/// been spliced. Same shape as [`resolve_step_refs`] — a batch per
/// definition, file-stamped by [`extend_located`], recursing into every body-bearing
/// step and every service lifecycle body.
///
/// A service's own bodies carry the **enclosing name** down, so `afkd_stop foo` written
/// inside `service foo` is recognised as `afkd_stop self` (§8's wait-edges amendment). A
/// workflow body has no owner: it is reachable from any service, so the executing service
/// is not statically known and the own-name rule cannot be checked there. That hole is
/// documented, not closed — closing it needs a call graph, and a workflow is already the
/// one place `self` itself cannot be resolved statically.
fn reject_bad_lifecycle_steps(
    workflows: &[Located<Workflow>],
    services: &[Located<Service>],
    service_namespaces: &HashMap<String, String>,
    names: &[(String, String)],
    errors: &mut Vec<Finding>,
) {
    for wf in workflows {
        let mut batch = Vec::new();
        // A workflow carries a namespace, so its unqualified lifecycle refs are
        // local-first to it (ADR-0072 §3); but no single service owns a workflow body,
        // so there is no `self` to resolve (the own-name §8 rule can't fire here).
        walk_for_bad_lifecycle(&wf.item.steps, None, &wf.item.namespace, names, &mut batch);
        extend_located(errors, &wf.file, batch);
    }
    for svc in services {
        let enclosing_ns = service_namespaces
            .get(&svc.item.name)
            .map_or("", String::as_str);
        // The owner carries its full literal *and* namespace so the self-check can
        // resolve a bare `afkd_stop x` inside `service foo::x` to self (local-first).
        let owner = Some((svc.item.name.as_str(), enclosing_ns));
        let mut batch = Vec::new();
        walk_for_bad_lifecycle(&svc.item.init, owner, enclosing_ns, names, &mut batch);
        walk_for_bad_lifecycle(&svc.item.on_trigger, owner, enclosing_ns, names, &mut batch);
        walk_for_bad_lifecycle(&svc.item.cleanup, owner, enclosing_ns, names, &mut batch);
        extend_located(errors, &svc.file, batch);
    }
}

/// One [`Step::AfkdLifecycle`]'s shape, as [`walk_for_bad_lifecycle`] hands it to the
/// checker — the step's own fields, borrowed off the tree.
struct LifecycleStep<'a> {
    action: LifecycleAction,
    target: &'a LifecycleTarget,
    wait: Option<bool>,
    timeout: Option<std::time::Duration>,
    line: usize,
}

/// Check one lifecycle step, pushing at most one fault. `owner` is the enclosing
/// service's `(full-name, namespace)`, or `None` inside a workflow; `enclosing_ns` is
/// the namespace the operand resolves local-first against (the owner's, or the
/// workflow's).
///
/// The precedence puts the two **shape** rules (§8's `afkd_start self`, §4's vacuous
/// self-wait) ahead of the `timeout`-without-a-wait rule, so a config that is wrong on
/// several counts hears the most fundamental fault. The unknown-name check runs last: it
/// is the only registry-aware one, and the shape rules read better before it.
fn check_lifecycle_step(
    step: LifecycleStep<'_>,
    owner: Option<(&str, &str)>,
    enclosing_ns: &str,
    names: &[(String, String)],
    errors: &mut Vec<ConfigError>,
) {
    let LifecycleStep {
        action,
        target,
        wait,
        timeout,
        line,
    } = step;
    let step = action.keyword();
    let is_self = matches!(target, LifecycleTarget::SelfService);
    // `afkd_stop foo { wait true }` written *inside* service `foo` is `afkd_stop self`
    // spelled differently (§8), and its `wait` defaults the same way: `false`.
    let targets_self =
        is_self || matches!(target, LifecycleTarget::Named(name) if targets_owner(name, owner));
    if is_self && action == LifecycleAction::Start {
        errors.push(ConfigError::SelfStartNotAllowed { line });
    } else if targets_self && wait == Some(true) {
        // Vacuous: the terminal edge such a wait would observe is the join of the very
        // thread that is waiting, so it can only ever resolve `Interrupted`.
        errors.push(ConfigError::SelfWaitNotAllowed { step, line });
    } else if timeout.is_some() && !wait.unwrap_or(!targets_self) {
        // A `timeout` bounds a wait; with `wait false` — or on a self-ish target, whose
        // `wait` defaults `false` — there is no wait to bound, so it is dead config. The
        // reasoning that makes `run_cmd`'s `detached` + `timeout` a fault today.
        errors.push(ConfigError::TimeoutWithoutWait { step, line });
    } else if let LifecycleTarget::Named(name) = target {
        let defs: Vec<(&str, &str)> = names
            .iter()
            .map(|(n, ns)| (n.as_str(), ns.as_str()))
            .collect();
        match resolve_name(name, enclosing_ns, &defs) {
            NameResolution::Found(_) => {}
            NameResolution::UnknownName => {
                let candidates: Vec<&str> = names.iter().map(|(n, _)| n.as_str()).collect();
                errors.push(ConfigError::UnknownService {
                    suggestion: crate::suggest::nearest(name, &candidates),
                    name: name.clone(),
                    line,
                });
            }
            NameResolution::UnknownNamespace {
                namespace,
                name: bare,
            } => {
                let suggestion =
                    nearest_sibling(&namespace, names.iter().map(|(_, ns)| ns.as_str()));
                errors.push(ConfigError::UnknownNamespace {
                    kind: "service",
                    name: bare,
                    namespace,
                    line,
                    suggestion,
                });
            }
        }
    }
}

/// Whether a bare/qualified `Named(name)` lifecycle target names the enclosing service
/// `owner` — the §8 own-name-is-self rule made namespace-aware for ADR-0072's
/// local-first resolution. A qualified or global name matches the owner's full literal
/// exactly (today's rule); a bare name matches when the owner is namespaced and
/// `owner_full == "{owner_ns}::{name}"` (a bare ref inside `service foo::x` resolves to
/// self). `None` (a workflow body) never targets self.
///
/// Folded like every other name comparison, so an `afkd_stop Afkd::Develop` inside
/// `service afkd::develop` is still `self` rather than a stop of a stranger.
fn targets_owner(name: &str, owner: Option<(&str, &str)>) -> bool {
    let Some((owner_full, owner_ns)) = owner else {
        return false;
    };
    let (name_fold, owner_fold) = (fold_name(name), fold_name(owner_full));
    name_fold == owner_fold
        || (!owner_ns.is_empty()
            && !name.contains("::")
            && owner_fold == format!("{}::{name_fold}", fold_name(owner_ns)))
}

/// Walk `steps`, checking every lifecycle verb against the enclosing service `owner`
/// (`None` in a workflow body). Recurses into every body-bearing step and keeps walking
/// after a hit, exactly as [`walk_and_resolve_step_refs`] does.
fn walk_for_bad_lifecycle(
    steps: &[Step],
    owner: Option<(&str, &str)>,
    enclosing_ns: &str,
    names: &[(String, String)],
    errors: &mut Vec<ConfigError>,
) {
    for step in steps {
        match step {
            Step::AfkdLifecycle {
                action,
                target,
                wait,
                timeout,
                line,
            } => check_lifecycle_step(
                LifecycleStep {
                    action: *action,
                    target,
                    wait: *wait,
                    timeout: *timeout,
                    line: *line,
                },
                owner,
                enclosing_ns,
                names,
                errors,
            ),
            Step::If {
                body, else_body, ..
            } => {
                walk_for_bad_lifecycle(body, owner, enclosing_ns, names, errors);
                walk_for_bad_lifecycle(else_body, owner, enclosing_ns, names, errors);
            }
            Step::Repeat { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => {
                walk_for_bad_lifecycle(body, owner, enclosing_ns, names, errors)
            }
            _ => {}
        }
    }
}

/// Reject the first `read_only`/`read_write` path in any `sandbox` policy that is
/// **relative** (ADR-0015 §4). The check is hermetic (ADR-0010): it inspects the
/// opaque policy tree for the two path-valued keys and rejects a non-absolute
/// path without canonicalizing — there is no anchor to resolve it against, and a
/// security boundary must be unambiguous.
///
/// This reads only the two structural path keys; it does **not** interpret the
/// policy's meaning (the `network` axis, the meet — that is the `afkd-sandbox`
/// algebra's job, ADR-0011 §6). It is purely a *shape* rule over carried strings.
///
/// **Why config naming `read_only`/`read_write` here is sanctioned (ADR-0015 §4),
/// not a leak of the "only `afkd-sandbox` interprets the sandbox axes" rule:**
/// `afkd-config` sits *below* `afkd-sandbox` in the crate DAG (config is the
/// vendor-free core; it physically cannot depend on `afkd-sandbox`), so these
/// two key strings cannot be imported from there — and config already names them
/// in its own sandbox-policy grammar. The check reads VALUE SHAPE (absolute vs
/// relative), never policy MEANING (the meet/network semantics stay
/// `afkd-sandbox`'s job); naming a grammar key it already owns to read the shape
/// of that key's value is not interpreting the sandbox axes.
fn reject_relative_sandbox_paths(sandboxes: &[Sandbox], errors: &mut Vec<Finding>) {
    for sb in sandboxes {
        for key in ["read_only", "read_write"] {
            for entry in sb.policy.entries().iter().filter(|e| e.key == key) {
                for path in entry_atoms(entry.value.as_ref()) {
                    // A `@{run:…}` ref survives the const pass as a literal, so measuring
                    // its absoluteness here would spuriously fault it (ADR-0011 §4.3):
                    // a context key (`@{run:scratch_dir}`) late-binds to a real path at
                    // spawn, and an illegal key gets its own precise `IllegalRunRef` from
                    // [`reject_illegal_run_refs`] — so the shape rule skips run refs
                    // entirely rather than double-faulting one as "relative".
                    if carries_run_ref(path) {
                        continue;
                    }
                    if !Path::new(path).is_absolute() {
                        errors.push(Finding {
                            file: sb.file.clone(),
                            error: ConfigError::RelativeSandboxPath {
                                sandbox: sb.name.clone(),
                                key: key.to_string(),
                                path: path.to_string(),
                                line: sb.line,
                            },
                        });
                    }
                }
            }
        }
    }
}

/// Whether `atom` carries a genuine `@{run:KEY}` reference of any kind — the tokens the
/// const pass leaves literal (`Reserved`). The **shape** rules (absolute-vs-relative)
/// skip these: their legality is [`reject_illegal_run_refs`]'s job, which either accepts
/// a context key (`@{run:scratch_dir}`, late-bound to a real path at spawn) or faults an
/// illegal one (`@{run:cost}`) with a precise `IllegalRunRef` — so the shape rule never
/// double-faults a run ref as merely "relative". An unterminated `@{run:` is literal text
/// (no key), so it is *not* skipped and stays subject to the shape rule.
fn carries_run_ref(atom: &str) -> bool {
    !crate::env::run_ref_keys(atom).is_empty()
}

/// Emit one [`ConfigWarning::SandboxOmitsScratch`] per top-level `sandbox` that does
/// **not** name the per-run scratch dir in a `read_write` path. Every run exports
/// `AFKD_SCRATCH_DIR`, but an unnamed scratch dir is **unreachable** under the sandbox
/// (ADR-0011 §4.3), so a step writing there fails at run time. The nudge stays
/// **non-fatal**: a tight sandbox around steps that never touch scratch is legitimate,
/// and a `run_cmd` body is opaque shell, so afkd cannot know statically whether this
/// config is broken. Static, off `raw.sandboxes`, the same locus as
/// [`reject_relative_sandbox_paths`]. Read-only scratch is nonsensical, so only a
/// `read_write` atom counts as naming it.
///
/// Only a sandbox that actually **confines the filesystem** (states a `read_only` or
/// `read_write` grant) can sensibly name scratch, so a grant-less sandbox is skipped:
/// an empty `sandbox { }` is already a fatal [`ConfigError::EmptySandbox`], and a
/// network-only sandbox binds no paths — nudging either to name a path is noise.
fn warn_unnamed_scratch_sandbox(sandboxes: &[Sandbox], warnings: &mut Vec<ConfigWarning>) {
    for sb in sandboxes {
        let confines_fs = sb.policy.has("read_only") || sb.policy.has("read_write");
        if !confines_fs {
            continue;
        }
        // A **substring** match, not exact equality: a composite
        // `read_write "@{run:scratch_dir}/sub"` names scratch just as `"@{run:scratch_dir}"`
        // does, since the composer late-binds the whole atom (ADR-0011 §4.3). Only the
        // `scratch_dir` key counts — a `@{run:name}` grant is the leaf, not the dir.
        let token = scratch_dir_ref();
        let names_scratch = sb
            .policy
            .entries()
            .iter()
            .filter(|e| e.key == "read_write")
            .flat_map(|e| entry_atoms(e.value.as_ref()))
            .any(|atom| atom.contains(&token));
        if !names_scratch {
            warnings.push(ConfigWarning::SandboxOmitsScratch {
                sandbox: sb.name.clone(),
                line: sb.line,
                file: sb.file.clone(),
            });
        }
    }
}

/// Emit one [`ConfigWarning::PausedQueue`] per top-level `queue` declared at
/// `parallelism 0`. A paused lane grants nothing — every member's run that comes due
/// waits until the lane is widened — which is exactly what the operator asked for, so it
/// is a **nudge**, never a fault: it names the lane and says its runs will wait, and the
/// exit code is unchanged. Without it a pause is invisible in a config otherwise, a
/// service simply never running with nothing to read it off.
///
/// Static, off `raw.queues`, the same locus as [`warn_unnamed_scratch_sandbox`], and it
/// carries the declaration's own `file`/`line` — the thing the operator edits, the
/// address [`reject_bad_queue_parallelism`] already cites.
///
/// Deliberately **declaration-only**: an `afkd_queue NAME { parallelism 0 }` step may sit
/// in an `if` branch or be one half of a hold-and-release pair, so `validate` cannot know
/// whether it ever pauses anything, and nudging there would be a lie as often as not.
fn warn_paused_queues(queues: &[Queue], warnings: &mut Vec<ConfigWarning>) {
    for queue in queues {
        if queue.parallelism == 0 {
            warnings.push(ConfigWarning::PausedQueue {
                queue: queue.name.clone(),
                line: queue.line,
                file: queue.file.clone(),
            });
        }
    }
}

/// One [`ConfigWarning::AutoInstancesOnQueue`] per service that declares `instances auto`
/// and names a lane **declared** at `parallelism 1` (a bare `queue NAME` or an empty
/// block declares 1). That lane serializes the pool's copies, so the pool buys no
/// capacity. Located at the service's own header, in the file it was written in.
///
/// A lane declared `0` is a hold, not a narrow lane: its pool waits at its base until the
/// lane is widened, and [`warn_paused_queues`] already names the lane. A wider lane is
/// what the operator bought. Declaration-only for the same reason as
/// [`warn_paused_queues`]: `afkd_queue` steps are not scanned.
///
/// Reads the authored `instances` map, because the lowered `Service`'s `pool` is only
/// stamped by [`expand_instances`]. A lane with no declaration is skipped, as it is
/// already an unknown-queue fault.
fn warn_auto_pool_on_narrow_lane(
    services: &[Located<Service>],
    instances: &HashMap<String, RawInstances>,
    queues: &[Queue],
) -> Vec<ConfigWarning> {
    services
        .iter()
        .filter(|svc| matches!(instances.get(&svc.item.name), Some(RawInstances::Auto)))
        .filter_map(|svc| {
            let lane = svc.item.queue.as_ref()?;
            let decl = queues.iter().find(|q| q.name == lane.name)?;
            (decl.parallelism == 1).then(|| ConfigWarning::AutoInstancesOnQueue {
                service: svc.item.name.clone(),
                queue: lane.name.clone(),
                line: svc.item.line,
                file: svc.file.clone(),
            })
        })
        .collect()
}

/// Reject the first service that **declared** a `work_dir` whose value is not
/// absolute. A working location must be absolute: a
/// relative path has no well-defined anchor, so it is a latent CWD-dependent footgun,
/// and the hermetic load-time check (ADR-0010) canonicalizes nothing. It is a pure
/// value-shape rule (`Path::is_absolute()`), the sandbox absolute-path rule's twin
/// one layer earlier — over `RawService` rather than the lowered `Service`, because
/// only the raw value carries the "was the key declared" signal.
///
/// It faults **iff** the key was declared (`work_dir_line.is_some()`) **and** the
/// value is not absolute — never on the absent-key default `.`, which every service
/// that omits the key shares. A *declared* relative path, including `work_dir "."`,
/// does fault.
fn reject_relative_service_work_dir(services: &[RawService], errors: &mut Vec<Finding>) {
    for svc in services {
        if let Some(line) = svc.work_dir_line {
            // A `@{run:…}` ref is skipped for the same reason a sandbox path carrying one
            // is (see [`reject_relative_sandbox_paths`]): it survives the const pass as a
            // literal and the runner late-binds it per run, so measuring its absoluteness
            // here would spuriously fault it — and an illegal key gets its own precise
            // `IllegalRunRef`. A non-ref relative `work_dir` still faults.
            if carries_run_ref(&svc.root.to_string_lossy()) {
                continue;
            }
            if !svc.root.is_absolute() {
                errors.push(Finding {
                    file: svc.file.clone(),
                    error: ConfigError::RelativeServiceWorkDir {
                        service: svc.name.clone(),
                        path: svc.root.display().to_string(),
                        line,
                    },
                });
            }
        }
    }
}

/// Reject each service whose `instances N` count is outside the accepted range
/// (`1..=MAX_INSTANCES`) — `0` (nothing to run) or `> MAX_INSTANCES` (ADR-0047
/// decision #6). Static and config-only: it reads the parsed count, never the
/// filesystem or environment. `instances auto` bounds nothing here: it authors no
/// count, and its pool is capped at the same `MAX_INSTANCES` at run time. Runs over the
/// **raw** services (one per authored block) so the `InvalidInstances` fault cites the
/// single block at its source line, never the N in-memory copies (decision #7), and
/// before `lower_services` moves the vec (`[[validate-consumes-raw-services]]`).
fn reject_bad_instances(services: &[RawService], errors: &mut Vec<Finding>) {
    for svc in services {
        let RawInstances::Fixed(count) = svc.instances else {
            continue;
        };
        if count == 0 || count > MAX_INSTANCES {
            errors.push(Finding {
                file: svc.file.clone(),
                error: ConfigError::InvalidInstances {
                    value: count.to_string(),
                    line: svc.line,
                },
            });
        }
    }
}

/// Reject each lane whose `parallelism N` is outside the accepted range
/// (`0..=MAX_QUEUE_PARALLELISM`) — only a width past the cap is left. A lane nothing can
/// hold is the **point** of `0`: it is a declared pause, the lane grants nothing until it
/// is widened, and [`warn_paused_queues`] nudges about it rather than faulting. Static and
/// config-only: it reads the parsed count and nothing else. The
/// grammar already rejected a non-numeric or absent operand at the `parallelism` key's own
/// line; this half cites the **declaration** line in the file `resolve` stamped, the
/// choice [`reject_bad_instances`] makes in citing the service's block header — the thing
/// the operator edits.
fn reject_bad_queue_parallelism(queues: &[Queue], errors: &mut Vec<Finding>) {
    for queue in queues {
        if queue.parallelism > MAX_QUEUE_PARALLELISM {
            errors.push(Finding {
                file: queue.file.clone(),
                error: ConfigError::InvalidQueueParallelism {
                    name: queue.name.clone(),
                    value: queue.parallelism.to_string(),
                    line: queue.line,
                },
            });
        }
    }
}

/// Reject each `afkd_queue NAME { parallelism N }` step whose width is outside the
/// accepted range (`0..=MAX_QUEUE_PARALLELISM`) — the declaration's own rule
/// ([`reject_bad_queue_parallelism`]), cited at the **step's** line rather than at the
/// lane's, because that is what this operator edits.
///
/// A batch per definition, file-stamped by [`extend_located`], recursing into every
/// body-bearing step and every service lifecycle body — [`reject_bad_lifecycle_steps`]'s
/// shape. Unlike that one it is registry-blind: only the number is judged here, the lane
/// having already resolved in [`resolve_step_refs`].
fn reject_bad_step_queue_width(
    workflows: &[Located<Workflow>],
    services: &[Located<Service>],
    errors: &mut Vec<Finding>,
) {
    for wf in workflows {
        let mut batch = Vec::new();
        walk_for_bad_step_queue_width(&wf.item.steps, &mut batch);
        extend_located(errors, &wf.file, batch);
    }
    for svc in services {
        let mut batch = Vec::new();
        walk_for_bad_step_queue_width(&svc.item.init, &mut batch);
        walk_for_bad_step_queue_width(&svc.item.on_trigger, &mut batch);
        walk_for_bad_step_queue_width(&svc.item.cleanup, &mut batch);
        extend_located(errors, &svc.file, batch);
    }
}

/// Walk `steps`, range-checking every `afkd_queue` width. Recurses into every
/// body-bearing step and keeps walking after a hit, exactly as
/// [`walk_for_bad_lifecycle`] does.
fn walk_for_bad_step_queue_width(steps: &[Step], errors: &mut Vec<ConfigError>) {
    for step in steps {
        match step {
            Step::AfkdQueue {
                queue,
                parallelism,
                line,
            } => {
                if *parallelism > MAX_QUEUE_PARALLELISM {
                    errors.push(ConfigError::InvalidQueueParallelism {
                        name: queue.clone(),
                        value: parallelism.to_string(),
                        line: *line,
                    });
                }
            }
            Step::If {
                body, else_body, ..
            } => {
                walk_for_bad_step_queue_width(body, errors);
                walk_for_bad_step_queue_width(else_body, errors);
            }
            Step::Repeat { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => walk_for_bad_step_queue_width(body, errors),
            _ => {}
        }
    }
}

/// Reject a definition whose name a service's instance copies could take (ADR-0047,
/// lang-v2 §12.5): **any** service named `<base>` **reserves** `<base>.0` … `<base>.9` in
/// its namespace, so a hand-written `worker.0` beside `service worker { … }` is a hard
/// fault rather than a silent duplicate.
///
/// The reserved set is exactly the names [`instance_name`] can mint — every index below
/// [`MAX_INSTANCES`], not only an in-range one for the authored count: `worker.5` beside
/// `instances 2` collides with nothing today, but raising the count to 6 later would
/// collide silently, and a count must always be safe to raise. `auto` reserves for the
/// same reason with none of the "later": it mints its names while the daemon runs. A name
/// no mint produces (`worker.10`, `worker.01`, v1's `worker+1`) is ordinary and loads —
/// [`instance_base`] recognises only the canonical shape. The reservation spans the
/// **whole** definition namespace (a `workflow worker.1` is the same collision), keyed on
/// `(namespace, bare)` exactly like [`check_unique_names`] via the shared
/// [`definition_names`]. A count of 1 (or none) reserves exactly as much — §12.5 names the
/// `auto`/above-1 case and carries every other v1 rule over, and this is one: a lifecycle
/// verb reads a family off the **live names** ([`crate::instance_family`], decision #8),
/// which is only sound while no hand-written service can wear a copy's name — and raising
/// a count to 2 must never be the edit that turns a clean config into a collision
/// (amended 2026-09-06).
///
/// Runs over the **raw** definitions, before expansion, so the fault cites authored
/// blocks and never the N in-memory copies (decision #7). The fault is located at the
/// digit-suffixed definition — the one the user edits — and names the base's line.
fn reject_reserved_instance_names(raw: &RawConfig, errors: &mut Vec<Finding>) {
    // `fold(namespace, bare) -> (authored line, authored namespace, authored base)`, for
    // every service. Built first so a config with no service at all pays one pass.
    //
    // Keyed folded like every other name registry, so `Afkd::Develop.1` is still
    // reserved by `service afkd::develop`; the authored spellings ride along because
    // `ReservedInstanceName.base` prints the base as the operator can find it.
    let bases: HashMap<(String, String), (usize, &str, &str)> = raw
        .services
        .iter()
        .map(|s| {
            let bare = bare_of(&s.name, &s.namespace);
            (
                (fold_name(&s.namespace), fold_name(bare)),
                (s.line, s.namespace.as_str(), bare),
            )
        })
        .collect();
    if bases.is_empty() {
        return;
    }
    for (name, namespace, line, file) in definition_names(raw) {
        let Some(base) = instance_base(bare_of(name, namespace)) else {
            continue;
        };
        // A base can never flag itself: its own bare name is strictly longer than the
        // base any suffix strips off it.
        if let Some(&(base_line, base_ns, base_bare)) =
            bases.get(&(fold_name(namespace), fold_name(base)))
        {
            errors.push(Finding {
                file: file.clone(),
                error: ConfigError::ReservedInstanceName {
                    name: name.to_string(),
                    // The base as the operator can find it: the spelling the `service`
                    // block authored, qualified when namespaced.
                    base: if base_ns.is_empty() {
                        base_bare.to_string()
                    } else {
                        format!("{base_ns}::{base_bare}")
                    },
                    base_line,
                    line,
                },
            });
        }
    }
}

/// Materialize each lowered service into its `instances` copies (ADR-0047) — the
/// final transformation on the clean-config path, after all validation ran over the
/// single authored block.
///
/// `Fixed(1)` (or absent, the default) pushes the service unchanged, under its bare
/// name; `Fixed(N >= 2)` pushes N byte-identical copies named by [`instance_name`] —
/// `base.0, base.1 … base.(N-1)` (lang-v2 §12.5) — so an expanded name stays an ordinary
/// identifier and a legal git ref and path segment once [`crate::name_segment`] folds
/// it. Going from 1 to 2 renames the service (`base` becomes `base.0`), which reconcile
/// treats as a drop and an add. Each copy carries two extra `env` bindings baked onto its
/// baseline: `AFKD_INSTANCE = i` (matching the suffix) and `AFKD_INSTANCE_COUNT = N`
/// (decision #5).
///
/// `Auto` pushes **copy 0 alone**, named `base.0` from the start (§12.5: "names are `.N`
/// from the start") — the pool's further copies are minted at run time, through the same
/// [`instance_name`] rule — with `AFKD_INSTANCE = 0` and, deliberately, **no**
/// `AFKD_INSTANCE_COUNT`: the `hash % COUNT == INSTANCE` sharding that var exists for
/// cannot be sound over a pool whose size changes, since a shard assigned to a copy that
/// is not alive would never be worked. It is the one expansion that stamps
/// [`Service::pool`], the single thing runtime learns about `instances`.
///
/// Every other field — `line`, `root`, `trigger`, `autostart`, `persist_runs`,
/// `stop_on_error`, `sandbox`, `init`, `on_trigger`, `cleanup`, `group` — is cloned
/// verbatim; the shared authored `line` keeps all copies going stale/reload together
/// under reconcile (`[[effectivedef-includes-source-line]]`). Sizings come from
/// `instances` (keyed by the authored name), defaulting to `Fixed(1)` for any service
/// not present.
pub(crate) fn expand_instances(
    services: Vec<Located<Service>>,
    instances: &HashMap<String, RawInstances>,
) -> Vec<Service> {
    let mut out = Vec::with_capacity(services.len());
    for located in services {
        let svc = located.item;
        let sizing = instances
            .get(&svc.name)
            .copied()
            .unwrap_or(RawInstances::Fixed(1));
        // The instance var every copy carries, copy 0 included; `AFKD_INSTANCE_COUNT` is
        // fixed-only, so it is pushed per branch rather than here.
        let instance_var = |index: usize| EnvBinding {
            name: ENV_INSTANCE.to_string(),
            value: index.to_string(),
            line: svc.line,
        };
        match sizing {
            // `instances 1` / absent ⇒ byte-for-byte today's service (decision #3):
            // no suffix, no injected vars.
            RawInstances::Fixed(count) if count <= 1 => out.push(svc),
            RawInstances::Fixed(count) => {
                for i in 0..count {
                    let mut copy = svc.clone();
                    copy.name = instance_name(&svc.name, i);
                    copy.env.push(instance_var(i));
                    copy.env.push(EnvBinding {
                        name: ENV_INSTANCE_COUNT.to_string(),
                        value: count.to_string(),
                        line: svc.line,
                    });
                    out.push(copy);
                }
            }
            RawInstances::Auto => {
                let mut copy0 = svc.clone();
                copy0.name = instance_name(&svc.name, 0);
                copy0.env.push(instance_var(0));
                copy0.pool = Some(PoolSpec::Auto);
                out.push(copy0);
            }
        }
    }
    out
}

/// The path atoms a `read_only`/`read_write` settings value carries: a scalar is
/// one path, a list is several, a flag (no value) is none.
fn entry_atoms(value: Option<&SettingsValue>) -> Vec<&str> {
    match value {
        Some(SettingsValue::Scalar(s)) => vec![s.as_str()],
        Some(SettingsValue::List(items)) => items.iter().map(String::as_str).collect(),
        None => Vec::new(),
    }
}

// ────────────────────────────────────────────────────────────────────────────
// The `@{run:…}` legality gate (ADR-0064 as amended).
//
// `run_lookup` (`crate::consts`) leaves **every** `@{run:KEY}` literal past the const
// pass, and the only per-key legality check is `afkd_engine::run_ref::check` on a vendor
// **comment**. Everywhere else an unknown `@{run:…}` would reach a child as literal text
// — a map access to a nonexistent key, which is a hard fault. This gate
// closes that hole over every **config-owned** value position, carrying per position the
// keys legal there: the **late-bind set** ([`crate::env::CONTEXT_KEYS`] —
// `scratch_dir`/`name`) where a context reference resolves, and the **empty set**
// everywhere else (a `runs_dir`, a trigger/bind/top value: nothing late-binds there).
//
// It deliberately does **not** walk agent/worker settings (claude-owned): the session
// `key` position keeps its own `@{run:thread}` gate (`app::lib`), and a comment keeps
// `run_ref::check`. So config never learns the facts/thread vocabulary (ADR-0006), yet
// every config-owned position is covered. The step recursion mirrors the interpreter's
// `bind_step`/`step_has_ref` value enumeration (a `run_cmd` cmd, the path steps, an
// `in_env` value, a guard leaf, a `run_agent` prompt) so the gate and the binder cannot
// drift on *which* operands late-bind.

/// The keys legal at a **late-binding** position — the run-context set, read as a slice
/// so it composes with the empty set `&[]` an empty-set position passes.
const LATE_BIND_KEYS: &[&str] = &crate::env::CONTEXT_KEYS;

/// Push an [`ConfigError::IllegalRunRef`] for every `@{run:KEY}` in `atom` whose key is
/// not in `legal` (the position's legal set — `LATE_BIND_KEYS`, or `&[]`). A context
/// key at a late-bind position, and any key at all at an empty-set position, faults; the
/// fault names the legal set and offers a `suggest::nearest` did-you-mean against it.
fn check_run_refs(atom: &str, legal: &[&str], line: usize, out: &mut Vec<ConfigError>) {
    for key in crate::env::run_ref_keys(atom) {
        if !legal.contains(&key) {
            out.push(ConfigError::IllegalRunRef {
                key: key.to_string(),
                legal: legal.iter().map(|k| (*k).to_string()).collect(),
                line,
                suggestion: crate::suggest::nearest(key, legal),
            });
        }
    }
}

/// Check every value atom in an **opaque settings tree** (a trigger/bind/top body)
/// against `legal`, recursing into nested blocks. Most such positions bind nothing, so
/// the gate passes `&[]` — any `@{run:…}` there is illegal. A `run_plugin` bag is the
/// exception: it is dispatched from inside a run, so it passes [`LATE_BIND_KEYS`].
fn check_settings_run_refs(tree: &SettingsTree, legal: &[&str], out: &mut Vec<ConfigError>) {
    for entry in tree.entries() {
        for atom in entry_atoms(entry.value.as_ref()) {
            check_run_refs(atom, legal, entry.line, out);
        }
        if let Some(block) = &entry.block {
            check_settings_run_refs(block, legal, out);
        }
    }
}

/// Check a sandbox policy: a `read_only`/`read_write` **path** late-binds
/// (`LATE_BIND_KEYS`), so `@{run:scratch_dir}` is legal there; every other value (the
/// `network` axis, any nested block) binds nothing.
fn check_sandbox_run_refs(sb: &Sandbox, out: &mut Vec<ConfigError>) {
    for entry in sb.policy.entries() {
        let legal: &[&str] = if entry.key == "read_only" || entry.key == "read_write" {
            LATE_BIND_KEYS
        } else {
            &[]
        };
        for atom in entry_atoms(entry.value.as_ref()) {
            check_run_refs(atom, legal, entry.line, out);
        }
        if let Some(block) = &entry.block {
            check_settings_run_refs(block, &[], out);
        }
    }
}

/// Walk a body's steps, checking every **operand** that late-binds against the run
/// context (`LATE_BIND_KEYS`) — the interpreter's `bind_step` enumeration. Identifier
/// positions (a `run_workflow`/`in_sandbox` name, an `in_worktree` rev) are deliberately
/// skipped, exactly as `bind_step` skips them: no run value late-binds there. The steps
/// carry no source line of their own, so an operand fault locates at `def_line` (the
/// enclosing definition header) — except an `in_env` value, which carries its binding's
/// own line.
fn walk_steps_for_run_refs(steps: &[Step], def_line: usize, out: &mut Vec<ConfigError>) {
    for step in steps {
        match step {
            Step::RunCmd { cmd, .. } => check_run_refs(cmd, LATE_BIND_KEYS, def_line, out),
            Step::PathExists { path }
            | Step::IsFile { path }
            | Step::IsDir { path }
            | Step::DeleteFile { path, .. }
            | Step::DeleteDir { path, .. }
            | Step::CreateDir { path, .. } => check_run_refs(path, LATE_BIND_KEYS, def_line, out),
            // The one command step whose *bag* late-binds: its values are the
            // plugin's call arguments, so `@{run:name}` there is the whole point.
            // The name and verb are identifier positions, skipped like every other.
            // The bag's entries carry their own lines, so a fault locates at the
            // offending setting rather than the definition header.
            Step::RunPlugin { props, .. } => check_settings_run_refs(props, LATE_BIND_KEYS, out),
            Step::RunAgent { over, .. } => {
                if let Prompt::Inline(text) | Prompt::File(text) = &over.prompt {
                    check_run_refs(text, LATE_BIND_KEYS, def_line, out);
                }
            }
            Step::InEnv { bindings, body } => {
                for b in bindings {
                    check_run_refs(&b.value, LATE_BIND_KEYS, b.line, out);
                }
                walk_steps_for_run_refs(body, def_line, out);
            }
            Step::If {
                guard,
                body,
                else_body,
            } => {
                walk_guard_for_run_refs(guard, def_line, out);
                walk_steps_for_run_refs(body, def_line, out);
                walk_steps_for_run_refs(else_body, def_line, out);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InParallel { body }
            | Step::ForEach { body, .. } => walk_steps_for_run_refs(body, def_line, out),
            _ => {}
        }
    }
}

/// Check every command leaf of a guard expression — the `if` arm of
/// [`walk_steps_for_run_refs`], mirroring the interpreter's `bind_guard`.
fn walk_guard_for_run_refs(guard: &Guard, def_line: usize, out: &mut Vec<ConfigError>) {
    match guard {
        Guard::Cmd(step) => {
            walk_steps_for_run_refs(std::slice::from_ref(step.as_ref()), def_line, out)
        }
        Guard::Not(inner) => walk_guard_for_run_refs(inner, def_line, out),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
            walk_guard_for_run_refs(lhs, def_line, out);
            walk_guard_for_run_refs(rhs, def_line, out);
        }
    }
}

/// Reject every `@{run:KEY}` reference illegal for its **config-owned** value position
/// (the coherence gate — see the module note above). Walks every late-binding position
/// (workflow/service bodies, service `env` baseline and `work_dir`, sandbox
/// `read_only`/`read_write` paths) against [`LATE_BIND_KEYS`], and every empty-set
/// position (`runs_dir`, `bind`/`top` bodies, trigger settings, a sandbox's non-path
/// values) against `&[]`. Located per construct's origin file, exactly like the other
/// body walks.
#[allow(clippy::too_many_arguments)]
fn reject_illegal_run_refs(
    workflows: &[Located<Workflow>],
    services: &[Located<Service>],
    sandboxes: &[Sandbox],
    runs_dirs: &[Located<RunsDirSetting>],
    binds: &[Located<BindSetting>],
    tops: &[Located<TopSetting>],
    errors: &mut Vec<Finding>,
) {
    for wf in workflows {
        let mut batch = Vec::new();
        walk_steps_for_run_refs(&wf.item.steps, wf.item.line, &mut batch);
        extend_located(errors, &wf.file, batch);
    }
    for svc in services {
        let s = &svc.item;
        let mut batch = Vec::new();
        walk_steps_for_run_refs(&s.init, s.line, &mut batch);
        walk_steps_for_run_refs(&s.on_trigger, s.line, &mut batch);
        walk_steps_for_run_refs(&s.cleanup, s.line, &mut batch);
        // The service `env` baseline late-binds (`service.rs`'s `context_for`); each
        // binding carries its own line.
        for b in &s.env {
            check_run_refs(&b.value, LATE_BIND_KEYS, b.line, &mut batch);
        }
        // `work_dir` late-binds too (the runner's `context_for`); a declared
        // `@{run:…}` lands in `root`, the absent-key default `.` carries none.
        check_run_refs(
            &s.root.to_string_lossy(),
            LATE_BIND_KEYS,
            s.line,
            &mut batch,
        );
        // A trigger's settings are **vendor-owned** and deliberately NOT walked here: a
        // lifecycle `comment` inside them is the one position where the post-run facts
        // (`@{run:duration}`, …) are legal, and the vendor's own `run_ref::check` (its
        // settings parser) owns that legality. Config is vendor-blind (ADR-0006) and
        // cannot tell a `comment` from another key, so walking triggers would spuriously
        // fault a legitimate `on_done` comment — exactly as the gate skips claude-owned
        // agent/worker settings to leave `session "@{run:thread}"` alone.
        extend_located(errors, &svc.file, batch);
    }
    for sb in sandboxes {
        let mut batch = Vec::new();
        check_sandbox_run_refs(sb, &mut batch);
        extend_located(errors, &sb.file, batch);
    }
    for rd in runs_dirs {
        let mut batch = Vec::new();
        check_run_refs(&rd.item.value, &[], rd.item.line, &mut batch);
        extend_located(errors, &rd.file, batch);
    }
    for b in binds {
        let mut batch = Vec::new();
        check_settings_run_refs(&b.item.settings, &[], &mut batch);
        extend_located(errors, &b.file, batch);
    }
    for t in tops {
        let mut batch = Vec::new();
        check_settings_run_refs(&t.item.settings, &[], &mut batch);
        extend_located(errors, &t.file, batch);
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Sandbox-widening lint (ADR-0011 §2, ADR-0015 §2) — warning-only.
//
// Nesting `in_sandbox` scopes composes as a **meet** (`crates/sandbox/src/lib.rs`
// `meet_network`/`meet_fs`): an inner scope can only ever *tighten*. An inner scope
// that declares access the enclosing meet does not grant is a silent footgun — the
// meet ignores the attempted widening, or (for a disjoint fs grant) annihilates the
// path to none (a confusing runtime "file not found"). This lint statically detects
// lexically nested scopes — including under the service `sandbox NAME` property,
// which seeds the outermost scope — where the inner would widen, and emits a
// [`ConfigWarning::SandboxWidening`]. It never faults (the run proceeds).
//
// It is a **hermetic re-implementation** of the meet's per-axis algebra: `afkd-config`
// sits *below* `afkd-sandbox` in the crate DAG, so it cannot call `meet_fs`/
// `meet_network`/`NetworkMode`. The rules below mirror that crate exactly (privilege
// orders `None<Loopback<Host` / `ReadOnly<ReadWrite`; `min` meet; unset axis = ⊤
// inherit; most-specific-prefix `level_access`; disjoint→none). Faithfulness is
// pinned by the unit tests and cross-checked against `crates/sandbox/src/lib.rs`.
//
// **Deliberate limitation:** it reasons over *declared* policy axes only — it does
// not model the runtime structural-dir forcing (working_dir/scratch → rw, ADR-0011
// §4.3), which config cannot see. It is a static lint, and warning-only, so a
// conservative extra warning never breaks a run.

/// One scope's declared policy, summarized for the widening lint — the config-side
/// mirror of `afkd-sandbox`'s `LevelPolicy`. Each axis is `None` when the scope set
/// no line for it (unset ⇒ ⊤ inherit, never a widening).
struct PolicySummary {
    /// The scope's sandbox NAME, for citing in the warning.
    name: String,
    /// The `network` mode this scope sets, or `None` when it set no `network` line.
    network: Option<WideningNetwork>,
    /// The scope's declared fs grant as `(prefix, mode)` entries (most-specific
    /// prefix wins at lookup), or `None` when it set no `read_only`/`read_write`
    /// line.
    fs: Option<Vec<(PathBuf, WideningFs)>>,
    /// The scope's sandbox-definition line, used as the diagnostic location when
    /// this scope is the widening **inner** one (an `in_sandbox`/service `sandbox`
    /// reference carries no line of its own).
    line: usize,
    /// The scope's sandbox-definition source file, stamped through `include`s.
    file: PathBuf,
}

/// The composed enclosing fs access at one path: the pointwise meet over the
/// enclosing scopes that **set** fs (mirrors `meet_fs` at a single path).
enum FsOuter {
    Unset,
    /// Some enclosing scope set fs but **none** covers the path ⇒ the meet drops it
    /// to none.
    Disjoint(String),
    /// The enclosing meet grants the path at `mode`; the name is the nearest scope
    /// that binds that (stricter) mode.
    Covered(WideningFs, String),
}

/// Compute the sandbox-widening warnings for a whole config, in encounter order:
/// every workflow body, then every service body with the service `sandbox NAME`
/// property (if any) seeded as the **outermost** scope. Runs on the Ok path only —
/// after every fault (incl. unknown-ref resolution) has passed — and never faults.
fn collect_sandbox_widening_warnings(
    workflows: &[Located<Workflow>],
    services: &[Located<Service>],
    service_namespaces: &HashMap<String, String>,
    sandboxes: &[Sandbox],
) -> Vec<ConfigWarning> {
    let mut out = Vec::new();
    for wf in workflows {
        let mut stack: Vec<PolicySummary> = Vec::new();
        // Every reference resolves local-first to the owner's namespace, exactly as
        // `resolve_step_refs` resolved it (ADR-0072 §3) — the lint must
        // summarize the same policy the run will apply.
        walk_for_widening(
            &wf.item.steps,
            &wf.item.namespace,
            sandboxes,
            &mut stack,
            &mut out,
        );
    }
    for svc in services {
        // The lowered `Service` has no namespace field; read the owner's namespace
        // captured off the raw services (`""` if somehow absent — a global scope).
        let enclosing_ns = service_namespaces
            .get(&svc.item.name)
            .map_or("", String::as_str);
        let svc = &svc.item;
        // The service `sandbox NAME` property is strict sugar over an *outermost*
        // `in_sandbox NAME` around each lifecycle body (ADR-0015 §2), so it seeds the
        // enclosing stack before the bodies are walked — a body's inner `in_sandbox`
        // then composes against it exactly as under a hand-written outer scope.
        let mut stack: Vec<PolicySummary> = Vec::new();
        if let Some(name) = &svc.sandbox {
            if let Some(sb) = resolve_sandbox(name, enclosing_ns, sandboxes) {
                stack.push(summarize_policy(sb));
            }
        }
        // The walk is push/pop-balanced, so the seeded scope survives across all
        // three bodies (the property confines init/run/cleanup alike).
        walk_for_widening(&svc.init, enclosing_ns, sandboxes, &mut stack, &mut out);
        walk_for_widening(
            &svc.on_trigger,
            enclosing_ns,
            sandboxes,
            &mut stack,
            &mut out,
        );
        walk_for_widening(&svc.cleanup, enclosing_ns, sandboxes, &mut stack, &mut out);
    }
    out
}

/// Resolve a `sandbox`/`in_sandbox` NAME to its definition from inside a definition of
/// namespace `enclosing_ns`, through the same [`resolve_name`] walk
/// [`StepDefs::resolve`] rejects with — so the lint reads the policy the run
/// will actually apply, and a namespaced config lints like its flat twin. `None` when
/// the name resolves to nothing.
fn resolve_sandbox<'a>(
    name: &str,
    enclosing_ns: &str,
    sandboxes: &'a [Sandbox],
) -> Option<&'a Sandbox> {
    let defs: Vec<(&str, &str)> = sandboxes
        .iter()
        .map(|s| (s.name.as_str(), s.namespace.as_str()))
        .collect();
    match resolve_name(name, enclosing_ns, &defs) {
        NameResolution::Found(full) => sandboxes.iter().find(|s| s.name == full),
        NameResolution::UnknownName | NameResolution::UnknownNamespace { .. } => None,
    }
}

/// Walk `steps` with `stack` as the enclosing scopes (outermost first), resolving each
/// reference from `enclosing_ns` (the owner definition's namespace). At each
/// `in_sandbox NAME`, compare the referenced policy against the composed enclosing
/// meet, emit any widening warning, then push it and recurse (lexical nesting).
fn walk_for_widening(
    steps: &[Step],
    enclosing_ns: &str,
    sandboxes: &[Sandbox],
    stack: &mut Vec<PolicySummary>,
    out: &mut Vec<ConfigWarning>,
) {
    for step in steps {
        match step {
            Step::InSandbox { name, body } => {
                // On the Ok path the name always resolves (`resolve_step_refs`
                // ran first, through the same walk); recurse defensively if it somehow
                // does not.
                match resolve_sandbox(name, enclosing_ns, sandboxes) {
                    Some(sb) => {
                        let summary = summarize_policy(sb);
                        out.extend(detect_widening(&summary, stack));
                        stack.push(summary);
                        walk_for_widening(body, enclosing_ns, sandboxes, stack, out);
                        stack.pop();
                    }
                    None => walk_for_widening(body, enclosing_ns, sandboxes, stack, out),
                }
            }
            Step::If {
                body, else_body, ..
            } => {
                walk_for_widening(body, enclosing_ns, sandboxes, stack, out);
                walk_for_widening(else_body, enclosing_ns, sandboxes, stack, out);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => {
                walk_for_widening(body, enclosing_ns, sandboxes, stack, out)
            }
            _ => {}
        }
    }
}

/// Summarize one sandbox definition's policy tree into a [`PolicySummary`], reading
/// the same axes `afkd-sandbox`'s `LevelPolicy::validate` does, through the same
/// `opt_scalar`/`list` accessors — so the lint sees exactly what the meet will,
/// including every line of a path list written on several lines.
fn summarize_policy(sb: &Sandbox) -> PolicySummary {
    let network = sb
        .policy
        .opt_scalar("network")
        .and_then(parse_widening_network);
    let ro = sb.policy.list("read_only");
    let rw = sb.policy.list("read_write");
    let fs = if ro.is_empty() && rw.is_empty() {
        None
    } else {
        Some(resolve_level_fs(&ro, &rw))
    };
    PolicySummary {
        name: sb.name.clone(),
        network,
        fs,
        line: sb.line,
        file: sb.file.clone(),
    }
}

/// Parse a `network` value into a [`WideningNetwork`], or `None` for an absent /
/// unparseable value (the axis is then treated as unset — a genuinely bad value is
/// `afkd-sandbox`'s fault at wire time, so the lint never double-reports it or fires
/// a false widening on it).
fn parse_widening_network(value: &str) -> Option<WideningNetwork> {
    match value {
        "none" => Some(WideningNetwork::None),
        "loopback" => Some(WideningNetwork::Loopback),
        "host" => Some(WideningNetwork::Host),
        _ => None,
    }
}

/// Resolve one level's fs grant, mirroring `afkd-sandbox`'s `resolve_level_fs`:
/// insert `read_only` then `read_write` into a path map so, for the **same exact
/// path**, the later `read_write` wins; distinct/nested paths coexist and
/// [`level_access`] does the most-specific-prefix lookup.
fn resolve_level_fs(read_only: &[String], read_write: &[String]) -> Vec<(PathBuf, WideningFs)> {
    let mut map: BTreeMap<PathBuf, WideningFs> = BTreeMap::new();
    for p in read_only {
        map.insert(PathBuf::from(p), WideningFs::ReadOnly);
    }
    for p in read_write {
        map.insert(PathBuf::from(p), WideningFs::ReadWrite);
    }
    map.into_iter().collect()
}

/// One level's access at `path`: the mode of the **most-specific declared prefix**
/// (longest ancestor-or-equal), or `None` if no declared prefix covers it — the
/// config-side mirror of `afkd-sandbox`'s `level_access`.
fn level_access(grant: &[(PathBuf, WideningFs)], path: &Path) -> Option<WideningFs> {
    grant
        .iter()
        .filter(|(prefix, _)| path.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.components().count())
        .map(|(_, mode)| *mode)
}

/// The enclosing network meet + the nearest scope that binds it: `min` over the
/// enclosing scopes that **set** network (mirrors `meet_network`), or `None` when
/// none set it (unset ⇒ inherit — an inner set value is not a widening).
fn enclosing_network(stack: &[PolicySummary]) -> Option<(WideningNetwork, String)> {
    let min = stack.iter().filter_map(|s| s.network).min()?;
    // Cite the nearest (innermost) enclosing scope that establishes the binding min.
    // `find` cannot miss (the min came from a set scope), but `?` keeps it panic-free.
    let name = stack
        .iter()
        .rev()
        .find(|s| s.network == Some(min))
        .map(|s| s.name.clone())?;
    Some((min, name))
}

/// The enclosing fs meet at one path (mirrors `meet_fs` pointwise): the `min` over
/// the enclosing scopes that **set** fs of each scope's [`level_access`], where any
/// non-covering scope poisons the path to none (disjoint).
fn enclosing_fs_access(stack: &[PolicySummary], path: &Path) -> FsOuter {
    // The enclosing scopes that SET fs, each paired with its grant slice — avoids
    // re-unwrapping `s.fs` below (and keeps the walk panic-free).
    let set: Vec<(&str, &[(PathBuf, WideningFs)])> = stack
        .iter()
        .filter_map(|s| s.fs.as_deref().map(|fs| (s.name.as_str(), fs)))
        .collect();
    if set.is_empty() {
        return FsOuter::Unset;
    }
    let mut mode: Option<WideningFs> = None; // fold start; ⊤ is the first covered mode
    for (_, fs) in &set {
        match level_access(fs, path) {
            Some(b) => mode = Some(mode.map_or(b, |a| a.min(b))),
            None => {
                // Some set-fs scope does not cover `path` ⇒ the meet drops it to
                // none; cite the nearest such scope (the accidental-lockout footgun).
                let name = set
                    .iter()
                    .rev()
                    .find(|(_, fs)| level_access(fs, path).is_none())
                    .map(|(n, _)| n.to_string())
                    .unwrap_or_default();
                return FsOuter::Disjoint(name);
            }
        }
    }
    // `mode` is `Some` here: `set` is non-empty and no scope poisoned the fold. The
    // `None` arm is unreachable but returns `Unset` rather than panicking.
    match mode {
        Some(m) => {
            // Cite the nearest enclosing scope that binds the composed (stricter) mode.
            let name = set
                .iter()
                .rev()
                .find(|(_, fs)| level_access(fs, path) == Some(m))
                .map(|(n, _)| n.to_string())
                .unwrap_or_default();
            FsOuter::Covered(m, name)
        }
        None => FsOuter::Unset,
    }
}

/// The widening warnings the `inner` scope raises against its enclosing `stack`:
/// network first, then each inner-declared fs path in sorted order. Empty when the
/// inner only tightens, matches, or sets an axis the enclosing scopes leave unset.
fn detect_widening(inner: &PolicySummary, stack: &[PolicySummary]) -> Vec<ConfigWarning> {
    let mut out = Vec::new();

    // Network: fires iff the inner SETS network, some enclosing scope set it, and the
    // enclosing meet is stricter than the inner (the meet's `min` would drop the
    // wider inner value).
    if let Some(in_net) = inner.network {
        if let Some((out_net, out_name)) = enclosing_network(stack) {
            if out_net < in_net {
                out.push(ConfigWarning::SandboxWidening {
                    inner: inner.name.clone(),
                    outer: out_name,
                    axis: WideningAxis::Network {
                        inner: in_net,
                        outer: out_net,
                    },
                    line: inner.line,
                    file: inner.file.clone(),
                });
            }
        }
    }

    // Fs: for each path the inner grants, compare against the enclosing meet at that
    // path. Only fires when some enclosing scope set fs (else the axis inherits).
    if let Some(in_fs) = &inner.fs {
        for (path, m_in) in in_fs {
            let (outer, out_name) = match enclosing_fs_access(stack, path) {
                FsOuter::Unset => continue,
                FsOuter::Disjoint(name) => (None, name),
                FsOuter::Covered(m_out, name) => {
                    if *m_in <= m_out {
                        continue; // tighten or match — not a widening.
                    }
                    (Some(m_out), name)
                }
            };
            out.push(ConfigWarning::SandboxWidening {
                inner: inner.name.clone(),
                outer: out_name,
                axis: WideningAxis::Fs {
                    path: path.clone(),
                    inner: *m_in,
                    outer,
                },
                line: inner.line,
                file: inner.file.clone(),
            });
        }
    }

    out
}

/// Reject a `break` that would escape past an enclosing `in_parallel` boundary
/// (ADR-0009 §5/§11), across every workflow and service body.
///
/// Crossing an `in_parallel` with `break` is incoherent — there is no loop for it
/// to target — so it is a load-time fault, in the same diagnostics path as
/// [`ConfigError::StrayComma`]. The walk is scoped to the **nearest enclosing
/// loop**, not the whole parallel subtree (§11): a `times` *inside* the parallel
/// is a legitimate enclosing loop, so a `break` within it is fine; only a `break`
/// whose nearest enclosing loop lies outside the parallel (or that has none) is
/// rejected.
fn reject_break_escaping_parallel(
    workflows: &[Located<Workflow>],
    services: &[Located<Service>],
    errors: &mut Vec<Finding>,
) {
    for wf in workflows {
        let mut batch = Vec::new();
        walk_for_escaping_break(&wf.item.steps, false, &mut batch);
        extend_located(errors, &wf.file, batch);
    }
    for svc in services {
        // All three lifecycle bodies reuse the Step grammar (ADR-0012 §2), so the
        // break-in-parallel rule applies to each — `init`/`cleanup` can hold an
        // `in_parallel` just as `on_trigger` can.
        let mut batch = Vec::new();
        walk_for_escaping_break(&svc.item.init, false, &mut batch);
        walk_for_escaping_break(&svc.item.on_trigger, false, &mut batch);
        walk_for_escaping_break(&svc.item.cleanup, false, &mut batch);
        extend_located(errors, &svc.file, batch);
    }
}

/// Walk `steps`, faulting on the first `break` that escapes a parallel boundary.
///
/// `in_parallel_since_loop` is the §11 predicate: whether an `in_parallel`
/// boundary has been crossed since the nearest enclosing `times` (or the top, if
/// none). Descending into a `times` body resets it to `false` (a fresh loop
/// in-scope for a `break`); descending into an `in_parallel` body sets it to
/// `true`. `if`/`worktree` bodies carry the flag through unchanged — they alter
/// neither the loop nor the parallel scope. A `break` faults iff the flag is set;
/// a `break` outside any parallel is *not* this fault (the "break outside a
/// times" rule is a separate, still-deferred check, per this module's TODO).
fn walk_for_escaping_break(
    steps: &[Step],
    in_parallel_since_loop: bool,
    errors: &mut Vec<ConfigError>,
) {
    for step in steps {
        match step {
            Step::Break { line } if in_parallel_since_loop => {
                errors.push(ConfigError::BreakEscapesParallel { line: *line });
            }
            Step::Break { .. } => {}
            // A `times` is a fresh enclosing loop: a `break` inside it targets
            // *it*, so the parallel-crossing flag resets within its body.
            Step::Repeat { body, .. } => walk_for_escaping_break(body, false, errors),
            // Entering a parallel body sets the flag for its descendants.
            Step::InParallel { body } => walk_for_escaping_break(body, true, errors),
            // `if` carries through both branches; `in_worktree`/`in_sandbox`/`in_env`
            // change neither scope: carry through.
            Step::If {
                body, else_body, ..
            } => {
                walk_for_escaping_break(body, in_parallel_since_loop, errors);
                walk_for_escaping_break(else_body, in_parallel_since_loop, errors);
            }
            Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InEnv { body, .. } => {
                walk_for_escaping_break(body, in_parallel_since_loop, errors);
            }
            // Leaf steps carry no body.
            _ => {}
        }
    }
}

/// Reject the first malformed or duplicated `env`/`in_env` binding (ADR-0023),
/// across every service `env` baseline and every reachable body.
///
/// A binding-level check — the same shape as the other walks: it validates each
/// service's `env` block, then walks every workflow body and each service
/// `init`/`on_trigger`/`cleanup` for `in_env` blocks. Only the name's *shape* and
/// intra-block uniqueness are config facts checked here.
fn reject_bad_env_bindings(
    workflows: &[Located<Workflow>],
    services: &[Located<Service>],
    errors: &mut Vec<Finding>,
) {
    for wf in workflows {
        let mut batch = Vec::new();
        walk_for_env(&wf.item.steps, &mut batch);
        extend_located(errors, &wf.file, batch);
    }
    for svc in services {
        let mut batch = Vec::new();
        validate_env_block(&svc.item.env, &mut batch);
        walk_for_env(&svc.item.init, &mut batch);
        walk_for_env(&svc.item.on_trigger, &mut batch);
        walk_for_env(&svc.item.cleanup, &mut batch);
        extend_located(errors, &svc.file, batch);
    }
}

/// Walk `steps`, validating every `in_env` binding block and recursing into every
/// body-bearing step (mirroring [`walk_and_resolve_step_refs`]).
fn walk_for_env(steps: &[Step], errors: &mut Vec<ConfigError>) {
    for step in steps {
        match step {
            Step::InEnv { bindings, body } => {
                validate_env_block(bindings, errors);
                walk_for_env(body, errors);
            }
            Step::If {
                body, else_body, ..
            } => {
                walk_for_env(body, errors);
                walk_for_env(else_body, errors);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InParallel { body } => walk_for_env(body, errors),
            _ => {}
        }
    }
}

/// Validate one binding block: each name well-formed (`[A-Za-z_][A-Za-z0-9_]*`) and
/// no name bound twice. An empty block is allowed (a no-op). One fault per binding is
/// recorded (a bad name preempts the duplicate check for that same binding).
fn validate_env_block(bindings: &[EnvBinding], errors: &mut Vec<ConfigError>) {
    let mut seen: Vec<&str> = Vec::new();
    for b in bindings {
        if !is_valid_env_name(&b.name) {
            errors.push(ConfigError::BadEnvName {
                name: b.name.clone(),
                line: b.line,
            });
            continue;
        }
        if seen.contains(&b.name.as_str()) {
            errors.push(ConfigError::DuplicateEnvKey {
                name: b.name.clone(),
                line: b.line,
            });
            continue;
        }
        seen.push(&b.name);
    }
}

/// Whether `name` is a well-formed environment variable name: a leading letter or
/// `_`, then letters, digits, or `_`. A C-locale `[A-Za-z_][A-Za-z0-9_]*` shape.
fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    //! Validation tests: the semantic faults this pass produces over the merged
    //! config — name uniqueness, repeated single-instance blocks, the
    //! service-must-have-a-trigger rule, and rejection of unrecognized core-block
    //! properties (with typo suggestions). Each drives the public load pipeline so
    //! the recorded data the grammar hands over is exercised end to end.
    //!
    //! The CORE blocks (service, agent, run_agent step) have a fixed key set the
    //! grammar records typos for. A `trigger`/`worker` *body*, by contrast, is
    //! vendor-blind, so an unrecognized key there is not a fault here — it is
    //! captured in settings and checked by the provider at wiring time (covered in
    //! the provider crates).

    use crate::*;
    use std::path::PathBuf;

    // The module-private ADR-0072 resolver, exercised directly by the resolution tests.
    use super::{resolve_name, NameResolution};

    /// Load a single in-memory main file named `afkd.conf`.
    fn load(src: &str) -> Result<Config, ConfigError> {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
    }

    /// Build a single-char (optionally `ctrl-`) [`KeyChord`] for the keymap tests —
    /// enough for the char/chord bindings they assert (they never expect a named key).
    fn chord(atom: &str) -> KeyChord {
        let (ctrl, rest) = match atom.strip_prefix("ctrl-") {
            Some(rest) => (true, rest),
            None => (false, atom),
        };
        let mut chars = rest.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => KeyChord {
                ctrl,
                key: KeyToken::Char(c),
            },
            _ => panic!("the keymap test helper only builds single-char chords, got `{atom}`"),
        }
    }

    /// The named-key twin of [`chord`] (`left`, `right`, …) — the two lane verbs bind an
    /// arrow beside their letter, so their assertions need one.
    fn named(key: NamedKey) -> KeyChord {
        KeyChord {
            ctrl: false,
            key: KeyToken::Named(key),
        }
    }

    #[test]
    fn unknown_key_at_the_agent_level_is_rejected() {
        // The agent level is a fixed-key core block `{timeout, worker}`; a vendor key
        // written here (it belongs inside the worker block) is an unknown property.
        let err = load(r#"agent a { model opus }"#).unwrap_err();
        match err {
            ConfigError::UnknownProperty { key, context, .. } => {
                assert_eq!(key, "model");
                assert_eq!(context, "agent");
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    #[test]
    fn unknown_agent_key_near_a_core_key_earns_a_suggestion() {
        // A near-miss of a core agent key earns a "did you mean …?" candidate.
        let err = load(r#"agent a { timout 5m }"#).unwrap_err();
        assert_eq!(err.suggestion(), Some("timeout"));
    }

    #[test]
    fn duplicate_worker_block_in_one_agent_is_rejected() {
        let err = load(
            r#"
            agent a {
              worker test-worker { model opus }
              worker test-worker { model sonnet }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateBlock {
                keyword,
                owner,
                name,
                ..
            } => {
                assert_eq!(keyword, "worker");
                assert_eq!(owner, "agent");
                assert_eq!(name, "a");
            }
            other => panic!("expected duplicate-block, got {other:?}"),
        }
    }

    #[test]
    fn unknown_property_in_service_block_is_rejected() {
        let err = load(r#"service s { trigger interval { } rooot "/x" }"#).unwrap_err();
        match err {
            ConfigError::UnknownProperty { key, context, .. } => {
                assert_eq!(key, "rooot");
                assert_eq!(context, "service");
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    #[test]
    fn unknown_property_suggestion_points_at_the_valid_keys() {
        // Typos are steered toward the valid service keys — a near-miss of
        // `work_dir` suggests `work_dir`, a near-miss of `run` suggests `run`.
        let err = load(r#"service s { trigger interval { } work_dr "/x" }"#).unwrap_err();
        assert_eq!(err.suggestion(), Some("work_dir"));
        let err = load(r#"service s { trigger interval { } rn "/x" }"#).unwrap_err();
        assert_eq!(err.suggestion(), Some("run"));
        // `root` is not a service key, so a `rooot` typo never resolves to it.
        let err = load(r#"service s { trigger interval { } rooot "/x" }"#).unwrap_err();
        assert_ne!(err.suggestion(), Some("root"));
    }

    #[test]
    fn a_wild_unknown_property_gets_no_suggestion() {
        let err = load(r#"service s { trigger interval { } zzzzzzzz "/x" }"#).unwrap_err();
        match err {
            ConfigError::UnknownProperty { suggestion, .. } => assert_eq!(suggestion, None),
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    #[test]
    fn unknown_key_in_run_agent_override_is_rejected() {
        // An unrecognized key in a `run_agent` override block is recorded by the
        // grammar and rejected here (ADR-0007 §4.1) — the same strictness as an
        // unknown agent-body key, tagged with the override context.
        let err = load(r#"workflow w { run_agent a { prmpt "hi" } }"#).unwrap_err();
        match err {
            ConfigError::UnknownProperty { key, context, .. } => {
                assert_eq!(key, "prmpt");
                assert_eq!(context, "run_agent override");
            }
            other => panic!("expected unknown-property, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_trigger_in_one_service_is_rejected() {
        // The latent silent-overwrite bug, fixed: a second trigger is a hard error,
        // detected the same way as a duplicate worker block.
        let err = load(
            r#"
            service s {
              trigger interval { every 1s }
              trigger interval { every 2s }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateBlock {
                keyword,
                owner,
                name,
                ..
            } => {
                assert_eq!(keyword, "trigger");
                assert_eq!(owner, "service");
                assert_eq!(name, "s");
            }
            other => panic!("expected duplicate-block, got {other:?}"),
        }
    }

    #[test]
    fn service_without_trigger_is_reported() {
        let err = load(r#"service svc { work_dir /tmp; run { run_cmd "true" } }"#).unwrap_err();
        match err {
            ConfigError::ServiceWithoutTrigger { name, .. } => assert_eq!(name, "svc"),
            other => panic!("expected service-without-trigger, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_top_level_name_is_a_hard_error() {
        let err = load("workflow dup { }\nworkflow dup { }\n").unwrap_err();
        match err {
            ConfigError::DuplicateDefinition {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!(name, "dup");
                // The two occurrences spelled it alike, so the fault carries one
                // spelling twice — and the wording stays "defined twice".
                assert_eq!(first_name, "dup");
                assert_eq!(first_line, 1);
                assert_eq!(second_line, 2);
            }
            other => panic!("expected duplicate-definition, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_name_across_categories_is_rejected() {
        let err = load("workflow same { }\nagent same { }\n").unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateDefinition { .. }));
    }

    // --- in_sandbox name-checks + relative-path ban (ADR-0015 §2/§4) -----------

    #[test]
    fn unknown_in_sandbox_reference_is_rejected_with_a_hint() {
        // An `in_sandbox NAME` step referencing an undefined sandbox is a load-time
        // fault, with a "did you mean …?" candidate over the DEFINED sandbox names
        // — the same shape as other missing-reference faults (ADR-0015 §2). The
        // reference is name-level only; no policy key is interpreted.
        let err = load(
            r#"
            sandbox repo-only { network none }
            service s {
              trigger interval { }
              run { in_sandbox repo-onlyy { run_cmd "true" } }
            }
            "#,
        )
        .unwrap_err();
        // The suggestion is carried as data and exposed via the public accessor
        // (so the renderer formats a hint without knowing any key list).
        assert_eq!(err.suggestion(), Some("repo-only"));
        match err {
            ConfigError::UnknownSandbox {
                name, suggestion, ..
            } => {
                assert_eq!(name, "repo-onlyy");
                assert_eq!(suggestion.as_deref(), Some("repo-only"));
            }
            other => panic!("expected unknown-sandbox, got {other:?}"),
        }
    }

    #[test]
    fn a_valid_in_sandbox_reference_resolves() {
        // An `in_sandbox` step naming a defined top-level sandbox loads cleanly
        // (resolution is name-level — the policy stays opaque). Paths are absolute
        // per the §4 ban.
        let cfg = load(
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              trigger interval { }
              run { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandboxes.len(), 1);
        match &cfg.services[0].on_trigger[0] {
            Step::InSandbox { name, .. } => assert_eq!(name, "repo-only"),
            other => panic!("expected in_sandbox, got {other:?}"),
        }
    }

    #[test]
    fn unknown_in_sandbox_reference_in_a_workflow_is_rejected() {
        // The walk covers named workflows too, including nested bodies.
        let err = load(
            r#"
            workflow w {
              in_worktree origin/main {
                in_sandbox missing { run_cmd "true" }
              }
            }
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::UnknownSandbox { .. }));
    }

    // --- ADR-0072 §3: qualified `ns::name` resolution ---------------------------

    /// The resolver's local-first / global-fallback / no-fallback-into-a-namespace
    /// rules, asserted directly on `resolve_name` — the one place "local wins" is
    /// *observable* (a whole-config load only pass/fails, so both defs present ⇒ clean
    /// either way). `Found` carries the matched literal, so the preference is proven.
    #[test]
    fn resolve_name_is_local_first_with_global_fallback() {
        // Qualified: exact match within the named namespace.
        assert_eq!(
            resolve_name("foo::prep", "", &[("foo::prep", "foo")]),
            NameResolution::Found("foo::prep".to_string()),
        );
        // Unqualified local-first: the same-namespace def wins over a global one.
        assert_eq!(
            resolve_name("prep", "foo", &[("foo::prep", "foo"), ("prep", "")]),
            NameResolution::Found("foo::prep".to_string()),
            "the local def must win over the global",
        );
        // Unqualified global fallback: no local def, so the global is reached.
        assert_eq!(
            resolve_name("prep", "foo", &[("prep", "")]),
            NameResolution::Found("prep".to_string()),
        );
        // No fallback *into* a namespace: an unqualified ref at global scope never
        // reaches a namespaced def.
        assert_eq!(
            resolve_name("prep", "", &[("foo::prep", "foo")]),
            NameResolution::UnknownName,
        );
    }

    /// The resolver's two "unknown" verdicts: a qualified ref into a namespace with no
    /// definitions is `UnknownNamespace`; a qualified ref into a *known* namespace but
    /// a wrong name is `UnknownName` — no fallback (ADR-0072 §3). A quoted global def
    /// (empty namespace) is never reached by a qualified ref (§9).
    #[test]
    fn resolve_name_distinguishes_unknown_namespace_from_unknown_name() {
        let defs = [("foo::prep", "foo")];
        assert_eq!(
            resolve_name("bar::prep", "", &defs),
            NameResolution::UnknownNamespace {
                namespace: "bar".to_string(),
                name: "prep".to_string(),
            },
        );
        assert_eq!(
            resolve_name("foo::nope", "", &defs),
            NameResolution::UnknownName,
        );
        // A quoted global `"foo::x"` def carries namespace ""; the qualified ref
        // `foo::x` splits and cannot match it — the namespace `foo` is unknown.
        assert_eq!(
            resolve_name("foo::x", "", &[("foo::x", "")]),
            NameResolution::UnknownNamespace {
                namespace: "foo".to_string(),
                name: "x".to_string(),
            },
        );
    }

    /// ADR-0073 §3 on this surface: the blamed namespace is the **first prefix that
    /// names no node**, where a node is any namespace some def sits at *or beneath*.
    #[test]
    fn resolve_name_blames_the_first_unresolvable_prefix() {
        let defs = [("a::b::c::prep", "a::b::c"), ("a::sib::prep", "a::sib")];
        // `a` and `a::b` are real (defs sit beneath them), so the middle typo is
        // blamed — the real prefixes above it are not, and neither is the whole path.
        assert_eq!(
            resolve_name("a::bb::prep", "", &defs),
            NameResolution::UnknownNamespace {
                namespace: "a::bb".to_string(),
                name: "prep".to_string(),
            },
        );
        // A first-segment typo blames one segment, however deep the reference.
        assert_eq!(
            resolve_name("aa::b::c::prep", "", &defs),
            NameResolution::UnknownNamespace {
                namespace: "aa".to_string(),
                name: "prep".to_string(),
            },
        );
        // A real-but-def-less intermediate namespace is a node: the reference is an
        // unknown *name*, not an unknown namespace.
        assert_eq!(
            resolve_name("a::b::prep", "", &defs),
            NameResolution::UnknownName,
        );
        // A namespace that merely shares a *segment prefix* is not an ancestor.
        assert_eq!(
            resolve_name("ab::prep", "", &defs),
            NameResolution::UnknownNamespace {
                namespace: "ab".to_string(),
                name: "prep".to_string(),
            },
        );
    }

    /// ADR-0073 §2: an unqualified reference walks the enclosing path **outward** —
    /// the enclosing namespace, then each shorter prefix, then global. Asserted
    /// directly on `resolve_name` because `Found` carries the matched literal, so
    /// *which rung won* is observable (a whole-config load only pass/fails).
    #[test]
    fn resolve_name_walks_the_enclosing_path_outward() {
        // Every rung declares a `prep`; from inside `a::b::c` the innermost wins.
        let all = [
            ("a::b::c::prep", "a::b::c"),
            ("a::b::prep", "a::b"),
            ("a::prep", "a"),
            ("prep", ""),
        ];
        for i in 0..all.len() {
            // Peel the nearer rungs away one at a time: the nearest surviving def is
            // the one the walk must land on.
            assert_eq!(
                resolve_name("prep", "a::b::c", &all[i..]),
                NameResolution::Found(all[i].0.to_string()),
                "rung {i} must win",
            );
        }
        // Exhausting the chain is `UnknownName`, never a namespace verdict — an
        // unqualified name names no namespace, however deep the scope it was written in.
        assert_eq!(
            resolve_name("prep", "a::b::c", &[("x::prep", "x")]),
            NameResolution::UnknownName,
        );
        // A **qualified** reference is absolute (§2): it never walks outward, so a
        // deep ref splits at the *last* `::` and matches only that exact def.
        assert_eq!(
            resolve_name("a::b::prep", "a::b::c", &all),
            NameResolution::Found("a::b::prep".to_string()),
        );
        assert_eq!(
            resolve_name("a::b::nope", "a::b::c", &all),
            NameResolution::UnknownName,
        );
    }

    /// The parity lock for ADR-0073 §2: the two resolution surfaces — `consts`'
    /// `@{NAME}` lookup and this module's sandbox-name resolver — fold the **same**
    /// `scope_chain`, so one fixture must land both on the same rung.
    ///
    /// The fixture is built so a wrong walk is visibly wrong: the winning defs sit at
    /// a **middle** rung with a global decoy of the same bare name, and *nothing* at
    /// the innermost rung. A surface that stopped at the innermost rung — today's
    /// depth-1 local-first — finds nothing there and takes the global decoy; a
    /// surface that jumped straight to global takes it too. The namespace path is
    /// wide/combining/non-ASCII, so a prefix cut that slipped a byte would panic.
    ///
    /// Each const's **value is the namespace it is declared in**, so the const
    /// surface reports its winning rung as a string and the two surfaces are compared
    /// to each other rather than to two hand-written expectations.
    #[test]
    fn both_surfaces_pick_the_same_rung() {
        let outer = "räksmörgås";
        let middle = "räksmörgås::日本";
        let cfg = load(&format!(
            "const X \"\"\n\
             const {outer}::X \"{outer}\"\n\
             const {middle}::X \"{middle}\"\n\
             sandbox X {{ network none\nread_only \"/global\" }}\n\
             sandbox {outer}::X {{ network none\nread_only \"/outer\" }}\n\
             sandbox {middle}::X {{ network none\nread_only \"/middle\" }}\n\
             service {middle}::e\u{0301}tage::svc {{ sandbox X\n\
               trigger interval {{ every 1h }} run {{ run_cmd \"@{{X}}\" }} }}",
        ))
        .unwrap();

        // Surface 1 — the unqualified `@{X}` resolved by `consts::local_first`, which
        // reports the namespace of the const it landed on.
        let const_rung = match &cfg.services[0].on_trigger[0] {
            Step::RunCmd { cmd, .. } => cmd.clone(),
            other => panic!("expected a run_cmd, got {other:?}"),
        };

        // Surface 2 — the unqualified `sandbox X` property resolved by `resolve_name`,
        // over the written name and the def table read back off the *same* load.
        let written = cfg.services[0].sandbox.as_deref().expect("a sandbox name");
        let defs: Vec<(&str, &str)> = cfg
            .sandboxes
            .iter()
            .map(|b| (b.name.as_str(), b.namespace.as_str()))
            .collect();
        let sandbox_rung = match resolve_name(written, &format!("{middle}::e\u{0301}tage"), &defs) {
            NameResolution::Found(full) => cfg
                .sandboxes
                .iter()
                .find(|b| b.name == full)
                .expect("the resolved sandbox")
                .namespace
                .clone(),
            other => panic!("expected the sandbox to resolve, got {other:?}"),
        };

        assert_eq!(
            const_rung, sandbox_rung,
            "both surfaces must land on the same rung",
        );
        assert_eq!(
            const_rung, middle,
            "and that rung is the middle one, not the innermost or the global decoy",
        );
    }

    /// A qualified `run_workflow foo::task` / `run_agent foo::a` reference is
    /// resolved and stamped at load, and a reference already written in full stamps to
    /// itself — the literal the namespaced definition carries, which is what the
    /// engine's exact-name lookup needs.
    #[test]
    fn namespaced_run_workflow_and_run_agent_load() {
        let cfg = load(
            r#"
            agent foo::a { worker claude { model "opus" } }
            workflow foo::task {
              run_agent foo::a { prompt "do it" }
            }
            service s {
              trigger interval { }
              run { run_workflow foo::task }
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.workflows[0].name, "foo::task");
        assert_eq!(cfg.workflows[0].namespace, "foo");
        assert!(matches!(
            &cfg.services[0].on_trigger[0],
            Step::RunWorkflow { name } if name == "foo::task"
        ));
        assert!(matches!(
            &cfg.workflows[0].steps[0],
            Step::RunAgent { name, .. } if name == "foo::a"
        ));
    }

    // --- resolve-and-stamp: `run_workflow` / `run_agent` / `in_sandbox` -----------

    /// The name every stamped reference in `cfg` carries, in walk order: each
    /// `run_workflow`/`run_agent`/`in_sandbox` name found anywhere in a workflow or
    /// service body, paired with the keyword that carried it.
    fn stamped_refs(cfg: &Config) -> Vec<(&'static str, String)> {
        fn walk(steps: &[Step], out: &mut Vec<(&'static str, String)>) {
            for step in steps {
                match step {
                    Step::RunWorkflow { name } => out.push(("run_workflow", name.clone())),
                    Step::RunAgent { name, .. } => out.push(("run_agent", name.clone())),
                    Step::InSandbox { name, body } => {
                        out.push(("in_sandbox", name.clone()));
                        walk(body, out);
                    }
                    Step::If {
                        body, else_body, ..
                    } => {
                        walk(body, out);
                        walk(else_body, out);
                    }
                    Step::Repeat { body, .. }
                    | Step::InWorktree { body, .. }
                    | Step::InEnv { body, .. }
                    | Step::InParallel { body }
                    | Step::ForEach { body, .. } => walk(body, out),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        for wf in &cfg.workflows {
            walk(&wf.steps, &mut out);
        }
        for svc in &cfg.services {
            walk(&svc.init, &mut out);
            walk(&svc.on_trigger, &mut out);
            walk(&svc.cleanup, &mut out);
        }
        out
    }

    /// The card's three regression configs, fused — a bare `run_workflow task`,
    /// `run_agent coder` and `in_sandbox box` inside namespace `foo` each resolve to
    /// the `foo::` definition and are **stamped** with it, so the engine's literal
    /// lookup finds them. The bare `run_agent 編集者` inside `workflow foo::task`
    /// pins two things at once: resolution is **lexical** (it resolves against the
    /// workflow's own namespace, not the invoking service's), and the bare/qualified
    /// split is computed on `::` boundaries rather than bytes, so a multi-byte name
    /// survives it.
    #[test]
    fn bare_step_refs_stamp_the_local_definition() {
        let cfg = load(
            r#"
            workflow foo::task {
              run_agent 編集者 { prompt "レビューして" }
            }
            agent foo::coder { worker claude { model "opus" } }
            agent foo::編集者 { worker claude { model "opus" } }
            sandbox foo::box { network none; read_write "/tmp" }
            service foo::bosse {
              work_dir "/tmp"
              trigger interval { every 1h }
              init {
                run_workflow task
                run_agent coder { prompt "ship it" }
                in_sandbox box { run_cmd "echo OK" }
              }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            stamped_refs(&cfg),
            vec![
                ("run_agent", "foo::編集者".to_string()),
                ("run_workflow", "foo::task".to_string()),
                ("run_agent", "foo::coder".to_string()),
                ("in_sandbox", "foo::box".to_string()),
            ],
        );
    }

    /// The walk reaches a reference inside **every** body-bearing step, not just
    /// the top level of a body — the reach the merged pass must not lose. One service
    /// buries a bare local reference under each wrapper in turn.
    #[test]
    fn step_refs_resolve_in_every_body_bearing_step() {
        let cfg = load(
            r#"
            workflow foo::task { run_cmd "true" }
            agent foo::coder { worker claude { model "opus" } }
            sandbox foo::box { network none; read_write "/tmp" }
            service foo::bosse {
              work_dir "/tmp"
              trigger interval { every 1h }
              init {
                if is_file "/tmp/x" { run_workflow task } else { run_agent coder { prompt "p" } }
              }
              run {
                times 2 { run_workflow task }
                in_parallel { run_workflow task }
                in_env { K "v" } { run_workflow task }
                in_worktree origin/main { run_workflow task }
                in_sandbox box { run_agent coder { prompt "p" } }
              }
              cleanup { run_workflow task }
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            stamped_refs(&cfg),
            vec![
                ("run_workflow", "foo::task".to_string()),
                ("run_agent", "foo::coder".to_string()),
                ("run_workflow", "foo::task".to_string()),
                ("run_workflow", "foo::task".to_string()),
                ("run_workflow", "foo::task".to_string()),
                ("run_workflow", "foo::task".to_string()),
                ("in_sandbox", "foo::box".to_string()),
                ("run_agent", "foo::coder".to_string()),
                ("run_workflow", "foo::task".to_string()),
            ],
        );
    }

    /// A bare reference that no local definition matches falls back to
    /// the global one — and a local definition, when there is one, wins over it.
    #[test]
    fn a_bare_step_ref_falls_back_to_a_global_definition() {
        let global_only = r#"
            workflow task { run_cmd "true" }
            agent coder { worker claude { model "opus" } }
            sandbox box { network none; read_write "/tmp" }
            service foo::bosse {
              work_dir "/tmp"
              trigger interval { every 1h }
              init {
                run_workflow task
                run_agent coder { prompt "p" }
                in_sandbox box { run_cmd "true" }
              }
              run { run_cmd "true" }
            }
        "#;
        assert_eq!(
            stamped_refs(&load(global_only).unwrap()),
            vec![
                ("run_workflow", "task".to_string()),
                ("run_agent", "coder".to_string()),
                ("in_sandbox", "box".to_string()),
            ],
        );
        // Add a local decoy of each kind: every reference now lands on `foo::`.
        let with_local = format!(
            r#"
            workflow foo::task {{ run_cmd "true" }}
            agent foo::coder {{ worker claude {{ model "opus" }} }}
            sandbox foo::box {{ network none; read_write "/tmp" }}
            {global_only}
            "#
        );
        assert_eq!(
            stamped_refs(&load(&with_local).unwrap()),
            vec![
                ("run_workflow", "foo::task".to_string()),
                ("run_agent", "foo::coder".to_string()),
                ("in_sandbox", "foo::box".to_string()),
            ],
        );
    }

    /// A **qualified** reference never falls back. With only a global
    /// `workflow task`, `run_workflow foo::task` written inside `foo` faults — as
    /// `UnknownWorkflow` when `foo` is a known node (it holds some other definition),
    /// and as the kind-scoped `UnknownNamespace` when nothing of that kind sits there.
    #[test]
    fn a_qualified_step_ref_never_falls_back() {
        let err = load(
            r#"
            workflow task { run_cmd "true" }
            workflow foo::other { run_cmd "true" }
            service foo::bosse {
              trigger interval { }
              run { run_workflow foo::task }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownWorkflow { name, .. } => assert_eq!(name, "foo::task"),
            other => panic!("expected unknown-workflow, got {other:?}"),
        }
        // `foo` names no workflow at all ⇒ the namespace itself is unknown *for
        // workflows*, even though a `foo::` agent makes it a node for agents.
        let err = load(
            r#"
            workflow task { run_cmd "true" }
            agent foo::coder { worker claude { model "opus" } }
            service s {
              trigger interval { }
              run { run_workflow foo::task }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                kind,
                name,
                namespace,
                ..
            } => {
                assert_eq!(kind, "workflow");
                assert_eq!(name, "task");
                assert_eq!(namespace, "foo");
            }
            other => panic!("expected unknown-namespace, got {other:?}"),
        }
        // The agent twin, asserted the same way.
        let err = load(
            r#"
            agent coder { worker claude { model "opus" } }
            agent foo::other { worker claude { model "opus" } }
            service foo::bosse {
              trigger interval { }
              run { run_agent foo::coder { prompt "p" } }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownAgent { name, .. } => assert_eq!(name, "foo::coder"),
            other => panic!("expected unknown-agent, got {other:?}"),
        }
    }

    /// An undefined `run_workflow`/`run_agent` name is a hard
    /// load fault carrying the name as written, a did-you-mean over the defined names,
    /// and the line `0` a step reference always reports (the retained `UnknownSandbox`
    /// wart — a `Step` records no line of its own).
    #[test]
    fn an_undefined_run_workflow_or_run_agent_faults() {
        let err = load(
            r#"
            workflow deploy { run_cmd "true" }
            service s {
              trigger interval { }
              run { run_workflow deployy }
            }
            "#,
        )
        .unwrap_err();
        assert_eq!(err.suggestion(), Some("deploy"));
        assert_eq!(err.line(), Some(0));
        match err {
            ConfigError::UnknownWorkflow {
                name,
                line,
                suggestion,
            } => {
                assert_eq!(name, "deployy");
                assert_eq!(line, 0);
                assert_eq!(suggestion.as_deref(), Some("deploy"));
            }
            other => panic!("expected unknown-workflow, got {other:?}"),
        }
        let err = load(
            r#"
            agent reviewer { worker claude { model "opus" } }
            service s {
              trigger interval { }
              run { run_agent reviwer { prompt "p" } }
            }
            "#,
        )
        .unwrap_err();
        assert_eq!(err.suggestion(), Some("reviewer"));
        match err {
            ConfigError::UnknownAgent { name, .. } => assert_eq!(name, "reviwer"),
            other => panic!("expected unknown-agent, got {other:?}"),
        }
    }

    /// The whole-service `sandbox NAME` property — sugar for an
    /// `in_sandbox` wrapping the whole body — stamps its resolved name too, so the
    /// app's sandbox registry and `doctor`'s readiness probe, both keyed on the
    /// qualified definition name, find it.
    #[test]
    fn the_service_sandbox_property_stamps_its_resolved_name() {
        let cfg = load(
            r#"
            sandbox foo::box { network none; read_write "/tmp" }
            service foo::bosse {
              work_dir "/tmp"
              sandbox box
              trigger interval { every 1h }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.services[0].sandbox.as_deref(), Some("foo::box"));
    }

    /// **Every** step
    /// reference in a loaded config matches some definition's name by exact string
    /// equality — the invariant the engine's namespace-blind `find(|x| &x.name ==
    /// name)` lookups rely on, and the reason their `unknown workflow`/`unknown
    /// agent`/`unknown sandbox` faults are unreachable from a config that loaded.
    ///
    /// The fixture is deliberately adversarial: nested namespaces, a global decoy of
    /// each kind, bare and qualified spellings side by side, a non-ASCII name, and
    /// references buried in wrapper bodies.
    #[test]
    fn every_step_reference_in_a_loaded_config_matches_a_definition_literally() {
        let cfg = load(
            r#"
            workflow task { run_cmd "global decoy" }
            agent coder { worker claude { model "opus" } }
            sandbox box { network none; read_write "/tmp" }

            workflow ops::task { run_cmd "true" }
            agent ops::coder { worker claude { model "opus" } }
            sandbox ops::box { network none; read_write "/tmp" }

            workflow ops::deep::編集 {
              run_workflow task
              run_agent coder { prompt "p" }
              in_sandbox box { run_cmd "true" }
            }
            agent ops::deep::coder { worker claude { model "opus" } }

            service ops::deep::svc {
              work_dir "/tmp"
              sandbox box
              trigger interval { every 1h }
              init { run_workflow 編集 }
              run {
                in_parallel {
                  run_workflow ops::task
                  run_agent ops::deep::coder { prompt "p" }
                }
                in_sandbox ops::box { run_workflow task }
              }
            }
            "#,
        )
        .unwrap();
        let workflows: Vec<&str> = cfg.workflows.iter().map(|w| w.name.as_str()).collect();
        let agents: Vec<&str> = cfg.agents.iter().map(|a| a.name.as_str()).collect();
        let sandboxes: Vec<&str> = cfg.sandboxes.iter().map(|s| s.name.as_str()).collect();
        for (keyword, name) in stamped_refs(&cfg) {
            let defined = match keyword {
                "run_workflow" => &workflows,
                "run_agent" => &agents,
                _ => &sandboxes,
            };
            assert!(
                defined.contains(&name.as_str()),
                "`{keyword} {name}` matches no definition literally; defined: {defined:?}",
            );
        }
        // The service `sandbox` property is the fourth reference site and obeys the
        // same invariant.
        let property = cfg.services[0].sandbox.clone().unwrap();
        assert!(sandboxes.contains(&property.as_str()));
        // …and the deep-namespace references really did resolve **outward**, rung by
        // rung, rather than passing on the global decoys: `workflow ops::deep::編集`'s
        // three bare references all miss `ops::deep` for their kind, so `task` and
        // `box` stop one rung out at `ops::`, while `coder` — which `ops::deep` does
        // define — never leaves it.
        assert_eq!(
            stamped_refs(&cfg)[0..3],
            [
                ("run_workflow", "ops::task".to_string()),
                ("run_agent", "ops::deep::coder".to_string()),
                ("in_sandbox", "ops::box".to_string()),
            ],
        );
    }

    /// A qualified `in_sandbox foo::box` and the
    /// `sandbox foo::box` property both resolve to the `foo`-namespaced sandbox; and a
    /// bare `prep` inside `service foo::svc` resolves local-first to `sandbox foo::prep`,
    /// then falls back to a global `sandbox prep` when only that exists.
    #[test]
    fn namespaced_in_sandbox_refs_resolve() {
        // Qualified step + property both resolve to the `foo`-namespaced sandbox.
        load(
            r#"
            sandbox foo::box { network none }
            service foo::svc {
              sandbox foo::box
              trigger interval { }
              run { in_sandbox foo::box { run_cmd "true" } }
            }
            "#,
        )
        .unwrap();
        // Bare `prep` inside `service foo::svc` resolves local-first to `foo::prep`.
        load(
            r#"
            sandbox foo::prep { network none }
            service foo::svc {
              trigger interval { }
              run { in_sandbox prep { run_cmd "true" } }
            }
            "#,
        )
        .unwrap();
        // With only a global `prep`, the same bare ref falls back to it.
        load(
            r#"
            sandbox prep { network none }
            service foo::svc {
              trigger interval { }
              run { in_sandbox prep { run_cmd "true" } }
            }
            "#,
        )
        .unwrap();
    }

    // --- the `queue` lane: reference resolution, and the resolved name it stores ---

    #[test]
    fn an_undeclared_queue_name_is_rejected_with_the_key_line_and_a_hint() {
        // The whole reason the declaration exists: a typo faults loudly instead of
        // silently buying that service a private lane of one. The line is the `queue`
        // key's own — a deliberate improvement on `UnknownSandbox`, which reports `0`.
        // The bag is on the reference too: a level never rescues an unresolvable name,
        // and the fault still points at the key rather than at the bag.
        let err = load(
            r#"
            queue heavy
            service s {
              work_dir "/tmp"
              queue heavey { priority high }
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownQueue {
                name,
                line,
                suggestion,
            } => {
                assert_eq!(name, "heavey");
                assert_eq!(
                    line, 5,
                    "the fault points at the `queue` key, not the header"
                );
                assert_eq!(suggestion.as_deref(), Some("heavy"));
            }
            other => panic!("expected UnknownQueue, got {other:?}"),
        }
        let err = load(
            r#"
            queue heavy
            service s {
              queue 媒体-lane
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownQueue {
                name, suggestion, ..
            } => {
                assert_eq!(name, "媒体-lane");
                assert_eq!(suggestion, None);
            }
            other => panic!("expected UnknownQueue, got {other:?}"),
        }
    }

    #[test]
    fn a_repeated_queue_declaration_is_a_duplicate_definition() {
        // Queues share the one definition namespace, so a repeat collides with itself
        // AND with a same-named definition of any other kind.
        let err = load(
            "queue heavy
queue heavy
",
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateDefinition {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!(
                    (name, first_name),
                    ("heavy".to_string(), "heavy".to_string())
                );
                assert_eq!((first_line, second_line), (1, 2));
            }
            other => panic!("expected DuplicateDefinition, got {other:?}"),
        }
        let err = load(
            "workflow heavy {
  run_cmd \"true\"
}
queue heavy
",
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateDefinition {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!(
                    (name, first_name),
                    ("heavy".to_string(), "heavy".to_string())
                );
                assert_eq!((first_line, second_line), (1, 4));
            }
            other => panic!("expected DuplicateDefinition, got {other:?}"),
        }
        // A namespaced twin is a different name and does not collide (ADR-0072 §3).
        load(
            "queue heavy
queue ops::heavy
",
        )
        .unwrap();
    }

    #[test]
    fn a_queue_reference_resolves_through_namespaces_and_is_stored_resolved() {
        // One declaration, reached two ways: bare from inside its own namespace, and
        // qualified from outside. Both lower to the SAME canonical string, which is
        // what makes them the same lane at run time — the app keys its slot registry
        // on this literal. Each spelling carries a **different** level, so the test also
        // proves the resolver stamps only the name: a level that leaked into the walk
        // would show up as the wrong one here.
        let cfg = load(
            r#"
            queue ops::heavy
            service ops::a {
              queue heavy { priority high }
              trigger interval { }
              run { run_cmd "true" }
            }
            service b {
              queue ops::heavy { priority low }
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            cfg.services[0].queue,
            Some(QueueRef {
                name: "ops::heavy".into(),
                priority: QueuePriority::High,
            })
        );
        assert_eq!(
            cfg.services[1].queue,
            Some(QueueRef {
                name: "ops::heavy".into(),
                priority: QueuePriority::Low,
            })
        );

        // A qualified reference into a namespace that declares no queue is the shared
        // kind-scoped fault, tagged `queue` — and, unlike a sandbox ref, it carries the
        // key's line.
        let err = load(
            r#"
            queue ops::heavy
            service s {
              queue nope::heavy
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                kind,
                name,
                namespace,
                line,
                ..
            } => {
                assert_eq!(kind, "queue");
                assert_eq!(namespace, "nope");
                assert_eq!(name, "heavy");
                assert_eq!(line, 4);
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
    }

    #[test]
    fn every_instance_copy_shares_the_one_resolved_lane() {
        let cfg = load(
            r#"
            queue ops::heavy
            service ops::worker {
              queue heavy { priority low }
              instances 3
              trigger interval { }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.services.len(), 3);
        for svc in &cfg.services {
            assert_eq!(
                svc.queue,
                Some(QueueRef {
                    name: "ops::heavy".into(),
                    // Every copy inherits the base's level too — one lane, N members, one
                    // place in the line each.
                    priority: QueuePriority::Low,
                })
            );
        }
    }

    // --- the `afkd_queue` step: the same lane resolution, at the step's line ---

    /// The step's operand resolves through the very path the service `queue NAME`
    /// property uses (ADR-0052 §11): the same registry, the same local-first rule, the
    /// same `UnknownQueue`/`UnknownNamespace` faults with the same did-you-mean — but
    /// re-lined onto the step, which has a line of its own where a property reference
    /// does not.
    #[test]
    fn an_afkd_queue_operand_resolves_against_the_declared_lanes() {
        // A near-miss inside a namespaced service, against a lane declared beside a
        // namespaced sibling: the fault names the nearest declared lane and points at
        // the `afkd_queue` keyword, not at the lane's declaration.
        let err = load(
            r#"
            queue build { parallelism 3 }
            queue ops::媒体-lane
            service ops::release {
              trigger interval { }
              run {
                run_cmd "true"
                afkd_queue biuld { parallelism 2 }
              }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownQueue {
                name,
                line,
                suggestion,
            } => {
                assert_eq!(name, "biuld");
                assert_eq!(line, 8, "the fault points at the step, not the declaration");
                assert_eq!(suggestion.as_deref(), Some("build"));
            }
            other => panic!("expected UnknownQueue, got {other:?}"),
        }
        // A qualified reference into a namespace that declares no lane is the shared
        // kind-scoped fault, tagged `queue` — re-lined onto the step too.
        let err = load(
            r#"
            queue ops::build
            service s {
              trigger interval { }
              run { afkd_queue nope::build { parallelism 2 } }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                kind,
                name,
                namespace,
                line,
                ..
            } => {
                assert_eq!(
                    (kind, namespace.as_str(), name.as_str()),
                    ("queue", "nope", "build")
                );
                assert_eq!(line, 5);
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
        // The positive half, and the one the engine depends on: a bare reference from
        // inside `ops` resolves local-first and the **canonical qualified name** is
        // stamped back onto the step, because the app keys its slot registry on that
        // literal. A workflow body resolves lexically against its own namespace, so both
        // carriers are covered here.
        let cfg = load(
            r#"
            queue ops::build
            workflow ops::swap {
              afkd_queue build { parallelism 1 }
            }
            service ops::release {
              trigger interval { }
              run {
                times 2 {
                  afkd_queue build { parallelism 3 }
                }
              }
            }
            "#,
        )
        .unwrap();
        let lane_of = |step: &Step| match step {
            Step::AfkdQueue {
                queue, parallelism, ..
            } => (queue.clone(), *parallelism),
            other => panic!("expected an afkd_queue step, got {other:?}"),
        };
        assert_eq!(
            lane_of(&cfg.workflows[0].steps[0]),
            ("ops::build".to_string(), 1)
        );
        match &cfg.services[0].on_trigger[0] {
            Step::Repeat { body, .. } => {
                assert_eq!(lane_of(&body[0]), ("ops::build".to_string(), 3))
            }
            other => panic!("expected a times step, got {other:?}"),
        }
    }

    /// The declaration's range rule (`0..=MAX_QUEUE_PARALLELISM`), cited at the
    /// **step's** own line rather than at the lane's — the choice `resolve_queue_refs`
    /// makes in citing the `queue` key. Two over-cap widths, on two different lines, so a
    /// "cites the declaration" bug cannot pass; and one of them inside a nested body, so
    /// the walk is not only a top-level one.
    ///
    /// `0` sits in the **accepted** loop below rather than in the fixture: a run body may
    /// pause a lane for the rest of the daemon's life, on the declaration's own terms.
    #[test]
    fn an_afkd_queue_width_is_range_checked_at_the_step_line() {
        let errors = collect(
            r#"
            queue build { parallelism 2 }
            service s {
              trigger interval { }
              run {
                afkd_queue build { parallelism 33 }
                if is_file "/tmp/x" {
                  afkd_queue build { parallelism 99 }
                }
              }
            }
            "#,
        );
        let widths: Vec<(String, String, usize)> = errors
            .errors
            .iter()
            .filter_map(|f| match &f.error {
                ConfigError::InvalidQueueParallelism { name, value, line } => {
                    Some((name.clone(), value.clone(), *line))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            widths,
            vec![
                ("build".to_string(), "33".to_string(), 6),
                ("build".to_string(), "99".to_string(), 8),
            ],
            "each width faults at the step that wrote it, not at the declaration"
        );
        // The rendered message names the range the operator has to stay inside. Read off
        // the **width** fault rather than off `errors[0]`, which is whatever finding
        // happens to sort first and need not be this rule's at all.
        let rendered = errors
            .errors
            .iter()
            .find_map(|f| match &f.error {
                e @ ConfigError::InvalidQueueParallelism { .. } => Some(e.to_string()),
                _ => None,
            })
            .expect("a width fault was raised");
        assert!(
            rendered.contains(&format!("from 0 to {MAX_QUEUE_PARALLELISM}")),
            "the fault must name the accepted range, got {rendered:?}"
        );
        // The ends of the range are accepted, at the step exactly as at the declaration —
        // `0` (a pause) included.
        for width in [0, 1, MAX_QUEUE_PARALLELISM] {
            load(&format!(
                "queue build\nservice s {{\n  trigger interval {{ }}\n  \
                 run {{ afkd_queue build {{ parallelism {width} }} }}\n}}\n"
            ))
            .unwrap_or_else(|e| panic!("parallelism {width} must load: {e:?}"));
        }
    }

    /// An `in_sandbox bar::box` whose namespace `bar` defines no sandbox is the new
    /// `UnknownNamespace{kind:"sandbox"}` (line `0`, a ref carries none of its own) —
    /// distinct from an `in_sandbox foo::bax` into the *known* namespace `foo`, which
    /// stays the plain `UnknownSandbox`.
    #[test]
    fn unknown_sandbox_namespace_is_its_own_fault() {
        let err = load(
            r#"
            sandbox foo::box { network none }
            service s {
              trigger interval { }
              run { in_sandbox bar::box { run_cmd "true" } }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                kind,
                name,
                namespace,
                line,
                ..
            } => {
                assert_eq!(kind, "sandbox");
                assert_eq!(namespace, "bar");
                assert_eq!(name, "box");
                assert_eq!(line, 0, "a sandbox reference carries no line of its own");
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
        // A known namespace with a typo'd name is the plain UnknownSandbox, now
        // hinting the whole `foo::box` segment-wise — the exact-name decoy `bar::bax` in
        // a far namespace loses.
        let err = load(
            r#"
            sandbox foo::box { network none }
            sandbox bar::bax { network none }
            service s {
              trigger interval { }
              run { in_sandbox foo::bax { run_cmd "true" } }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownSandbox {
                name, suggestion, ..
            } => {
                assert_eq!(name, "foo::bax");
                assert_eq!(suggestion.as_deref(), Some("foo::box"));
            }
            other => panic!("expected UnknownSandbox, got {other:?}"),
        }
        // A typo'd namespace `fooo` (one edit from the only defined namespace `foo`)
        // hints the nearest *namespace*, never a whole `ns::name`.
        let err = load(
            r#"
            sandbox foo::box { network none }
            service s {
              trigger interval { }
              run { in_sandbox fooo::box { run_cmd "true" } }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                namespace,
                suggestion,
                ..
            } => {
                assert_eq!(namespace, "fooo");
                assert_eq!(suggestion.as_deref(), Some("foo"));
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
    }

    // --- the per-service lifecycle verbs (ADR-0052 §8) --------------------------

    /// A config defining service `nightly` plus a workflow whose body is `body`.
    fn with_nightly(body: &str) -> String {
        format!(
            "service nightly {{\n  trigger none\n  run {{ run_cmd \"true\" }}\n}}\n\
             workflow w {{\n{body}\n}}\n"
        )
    }

    /// ADR-0052 §8: the name registry is static, so a lifecycle verb naming no
    /// defined service faults at load — at the *step's* line, with a did-you-mean
    /// over the service names.
    #[test]
    fn an_unknown_service_operand_faults_with_a_hint() {
        let err = load(&with_nightly("  afkd_stop nightlyy")).unwrap_err();
        match err {
            ConfigError::UnknownService {
                name,
                line,
                suggestion,
            } => {
                assert_eq!(name, "nightlyy");
                assert_eq!(line, 6, "the step's own line");
                assert_eq!(suggestion.as_deref(), Some("nightly"));
            }
            other => panic!("expected an unknown-service fault, got {other:?}"),
        }
    }

    /// ADR-0052 §8: a `self` start is nonsense — the service executing the step is
    /// already running — so it is rejected statically.
    #[test]
    fn afkd_start_self_is_a_load_error() {
        let err = load(&with_nightly("  afkd_start self")).unwrap_err();
        assert!(
            matches!(err, ConfigError::SelfStartNotAllowed { line: 6 }),
            "got {err:?}"
        );
    }

    /// One `init` step inside `service nightly` itself, so the own-name rule has an
    /// owner to check against. The step sits on line 3.
    fn inside_nightly(body: &str) -> String {
        format!("service nightly {{\n  trigger none\n  init {{\n{body}\n  }}\n  run {{ run_cmd \"true\" }}\n}}\n")
    }

    /// ADR-0052 §4/§8: a `self` wait is **vacuous** — the terminal edge it would observe
    /// is the join of the very thread that is waiting — so it can only ever resolve as
    /// interrupted. Rejected statically, on every verb.
    #[test]
    fn self_plus_wait_true_is_a_load_error() {
        let err = load(&with_nightly("  afkd_stop self { wait true }")).unwrap_err();
        match err {
            ConfigError::SelfWaitNotAllowed { step, line } => {
                assert_eq!(step, "afkd_stop");
                assert_eq!(line, 6);
            }
            other => panic!("expected a self-wait fault, got {other:?}"),
        }
    }

    /// §8's wait-edges amendment: `afkd_stop foo { wait true }` written *inside* service
    /// `foo` is `afkd_stop self { wait true }` spelled differently, and is the same
    /// vacuity — so it is the same load error.
    #[test]
    fn named_own_service_plus_wait_true_is_a_load_error() {
        let err = load(&inside_nightly("    afkd_stop nightly { wait true }")).unwrap_err();
        match err {
            ConfigError::SelfWaitNotAllowed { step, line } => {
                assert_eq!(step, "afkd_stop");
                assert_eq!(line, 4, "the step's own line");
            }
            other => panic!("expected a self-wait fault, got {other:?}"),
        }
    }

    /// The own-name rule needs an enclosing service to compare against. A workflow body
    /// is reachable from any service, so the executing service is not statically known:
    /// the same step loads clean there (documented hole, ADR-0052 §8), and so does a
    /// `wait true` naming a *different* service from inside a service body.
    #[test]
    fn the_own_name_rule_needs_an_owner_and_only_bites_its_own_name() {
        // In a workflow: no owner, so `nightly` is just a named other service.
        assert!(load(&with_nightly("  afkd_stop nightly { wait true }")).is_ok());
        // In another service's body: `nightly` genuinely is another service.
        let other = format!(
            "{}service driver {{\n  trigger none\n  init {{ afkd_stop nightly {{ wait true }} }}\n}}\n",
            "service nightly {\n  trigger none\n  run { run_cmd \"true\" }\n}\n"
        );
        assert!(load(&other).is_ok(), "a wait on another service is legal");
    }

    /// ADR-0052 §8: a `timeout` bounds a wait, so one with no wait to bound is dead
    /// config — an explicit `wait false`, or a self-ish target whose `wait` defaults
    /// `false`. The `Named` default *is* a wait, so a bare `timeout` on another service
    /// loads clean (below).
    #[test]
    fn a_timeout_without_a_wait_to_bound_is_a_load_error() {
        for body in [
            "  afkd_stop nightly { wait false; timeout 30s }",
            "  afkd_stop self { timeout 30s }",
        ] {
            match load(&with_nightly(body)).unwrap_err() {
                ConfigError::TimeoutWithoutWait { step, line } => {
                    assert_eq!(step, "afkd_stop", "{body}");
                    assert_eq!(line, 6, "{body}");
                }
                other => panic!("{body}: expected an orphaned-timeout fault, got {other:?}"),
            }
        }
        // The own-name twin: `nightly`'s `wait` defaults `false` inside `nightly`.
        let err = load(&inside_nightly("    afkd_stop nightly { timeout 30s }")).unwrap_err();
        assert!(
            matches!(err, ConfigError::TimeoutWithoutWait { line: 4, .. }),
            "got {err:?}"
        );
    }

    /// The positive control: `wait false`, an omitted `wait`, an explicit `wait true` on
    /// another service, and a bare `timeout` bounding that service's default wait all
    /// load clean.
    #[test]
    fn wait_false_loads_clean() {
        for body in [
            "  afkd_stop nightly { wait false }",
            "  afkd_stop nightly",
            "  afkd_restart nightly",
            "  afkd_trigger self",
            "  afkd_stop nightly { wait true }",
            "  afkd_stop nightly { timeout 30s }",
            "  afkd_stop nightly { wait true; timeout 30s }",
        ] {
            assert!(
                load(&with_nightly(body)).is_ok(),
                "{body} should load clean"
            );
        }
    }

    /// The walk recurses into every body-bearing step, in a workflow and in each of a
    /// service's three lifecycle bodies.
    #[test]
    fn lifecycle_steps_are_checked_in_nested_bodies_and_workflows() {
        // A workflow, through two body-bearing wrappers.
        let nested =
            load("workflow w {\n  in_parallel {\n    times 2 { afkd_stop ghost }\n  }\n}\n")
                .unwrap_err();
        assert!(
            matches!(nested, ConfigError::UnknownService { .. }),
            "nested workflow body: got {nested:?}"
        );

        // Each of a service's three lifecycle bodies, through an `if` body. `run` is
        // required, so it carries the bad step itself rather than a second copy.
        for (init, run, cleanup) in [
            (
                "if run_cmd \"true\" { afkd_stop ghost }",
                "run_cmd \"true\"",
                "",
            ),
            ("", "if run_cmd \"true\" { afkd_stop ghost }", ""),
            (
                "",
                "run_cmd \"true\"",
                "if run_cmd \"true\" { afkd_stop ghost }",
            ),
        ] {
            let src = format!(
                "service s {{\n  trigger none\n  init {{ {init} }}\n  \
                 run {{ {run} }}\n  cleanup {{ {cleanup} }}\n}}\n"
            );
            let err = load(&src).unwrap_err();
            assert!(
                matches!(err, ConfigError::UnknownService { .. }),
                "{src}: got {err:?}"
            );
        }
    }

    /// The registry is the **authored** service names, captured before
    /// `lower_services` drops a triggerless service: naming `db` raises only `db`'s
    /// own `ServiceWithoutTrigger`, never a spurious `UnknownService` on top of it.
    #[test]
    fn a_triggerless_service_still_registers_its_name() {
        let outcome = collect(
            "service db { run { run_cmd \"true\" } }\n\
             workflow w { afkd_stop db }\n",
        );
        assert!(has_error(&outcome, |e| matches!(
            e,
            ConfigError::ServiceWithoutTrigger { .. }
        )));
        assert!(
            !has_error(&outcome, |e| matches!(
                e,
                ConfigError::UnknownService { .. }
            )),
            "{:?}",
            outcome.errors
        );
        assert_eq!(outcome.errors.len(), 1, "{:?}", outcome.errors);
    }

    /// ADR-0072: a qualified `afkd_stop foo::a` resolves to the `foo`-namespaced
    /// service `foo::a`; a bare `afkd_stop a` inside `service foo::b` resolves
    /// local-first to `foo::a` too. Both load clean.
    #[test]
    fn namespaced_lifecycle_refs_resolve() {
        let base = "service foo::a {\n  trigger none\n  run { run_cmd \"true\" }\n}\n";
        // Qualified operand.
        load(&format!(
            "{base}service foo::b {{\n  trigger none\n  \
             init {{ afkd_stop foo::a }}\n  run {{ run_cmd \"true\" }}\n}}\n"
        ))
        .unwrap();
        // Bare operand, resolved local-first to `foo::a` from inside `service foo::b`.
        load(&format!(
            "{base}service foo::b {{\n  trigger none\n  \
             init {{ afkd_stop a }}\n  run {{ run_cmd \"true\" }}\n}}\n"
        ))
        .unwrap();
    }

    /// ADR-0072: a lifecycle operand into a namespace with no service is the new
    /// `UnknownNamespace{kind:"service"}`, at the step's own line — distinct from a
    /// wrong name in a known namespace (`UnknownService`).
    #[test]
    fn unknown_service_namespace_is_its_own_fault() {
        let err = load(
            "service foo::a {\n  trigger none\n  run { run_cmd \"true\" }\n}\n\
             workflow w {\n  afkd_stop bar::svc\n}\n",
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                kind,
                name,
                namespace,
                line,
                ..
            } => {
                assert_eq!(kind, "service");
                assert_eq!(namespace, "bar");
                assert_eq!(name, "svc");
                assert_eq!(line, 6, "the step's own line");
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
        // A wrong name in the *known* namespace `foo` stays UnknownService, now
        // hinting the whole `foo::svc` segment-wise — the exact-name decoy `bar::svd` in
        // a far namespace loses.
        let err = load(
            "service foo::svc {\n  trigger none\n  run { run_cmd \"true\" }\n}\n\
             service bar::svd {\n  trigger none\n  run { run_cmd \"true\" }\n}\n\
             workflow w {\n  afkd_stop foo::svd\n}\n",
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownService {
                name, suggestion, ..
            } => {
                assert_eq!(name, "foo::svd");
                assert_eq!(suggestion.as_deref(), Some("foo::svc"));
            }
            other => panic!("expected UnknownService, got {other:?}"),
        }
        // A typo'd namespace `fooo` (one edit from the only defined namespace `foo`)
        // hints the nearest *namespace* through the service arm.
        let err = load(
            "service foo::a {\n  trigger none\n  run { run_cmd \"true\" }\n}\n\
             workflow w {\n  afkd_stop fooo::svc\n}\n",
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                namespace,
                suggestion,
                ..
            } => {
                assert_eq!(namespace, "fooo");
                assert_eq!(suggestion.as_deref(), Some("foo"));
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
    }

    /// The soundness fix ADR-0072's local-first rule *requires*: because a bare
    /// `afkd_stop x` inside `service foo::x` now resolves to **self**, the §4 self-wait
    /// and the §8 timeout-default rules — which key off `targets_self` — must fire on
    /// the bare form too, else the vacuous config would fall silently through the
    /// unknown-name arm. The qualified `foo::x` form (full-literal self) is preserved,
    /// and a bare ref to a *different* local service stays clean.
    #[test]
    fn bare_self_ref_inside_a_namespaced_service_is_self() {
        // The step body inside `service foo::x`; `init` puts it on line 4.
        let in_foo_x = |body: &str| {
            format!(
                "service foo::x {{\n  trigger none\n  init {{\n    {body}\n  }}\n  \
                 run {{ run_cmd \"true\" }}\n}}\n"
            )
        };

        // Bare `afkd_stop x { wait true }` is a vacuous self-wait (§4).
        match load(&in_foo_x("afkd_stop x { wait true }")).unwrap_err() {
            ConfigError::SelfWaitNotAllowed { step, line } => {
                assert_eq!(step, "afkd_stop");
                assert_eq!(line, 4);
            }
            other => panic!("bare self-wait: expected SelfWaitNotAllowed, got {other:?}"),
        }
        // The qualified full-literal form is the same self, preserved.
        assert!(
            matches!(
                load(&in_foo_x("afkd_stop foo::x { wait true }")).unwrap_err(),
                ConfigError::SelfWaitNotAllowed { .. }
            ),
            "qualified self-wait must still fault",
        );
        // Bare `afkd_stop x { timeout 30s }` — self's `wait` defaults `false`, so the
        // timeout bounds nothing (§8). This is the arm that would silently pass without
        // the namespace-aware `targets_self`.
        assert!(
            matches!(
                load(&in_foo_x("afkd_stop x { timeout 30s }")).unwrap_err(),
                ConfigError::TimeoutWithoutWait { .. }
            ),
            "bare self timeout-default must fault",
        );
        // Contrast: a bare ref to a *different* local service is not self — clean.
        let two = "service foo::y {\n  trigger none\n  run { run_cmd \"true\" }\n}\n\
                   service foo::x {\n  trigger none\n  \
                   init {\n    afkd_stop y { wait true }\n  }\n  run { run_cmd \"true\" }\n}\n";
        assert!(
            load(two).is_ok(),
            "a wait on another local service is legal"
        );
    }

    #[test]
    fn a_relative_read_write_path_is_rejected() {
        // ADR-0015 §4: a relative `read_write` path in a sandbox policy is a
        // load-time fault naming the sandbox, the key, and the offending path.
        let err = load(
            r#"
            sandbox repo-only { network none; read_write "." }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::RelativeSandboxPath {
                sandbox, key, path, ..
            } => {
                assert_eq!(sandbox, "repo-only");
                assert_eq!(key, "read_write");
                assert_eq!(path, ".");
            }
            other => panic!("expected relative-sandbox-path, got {other:?}"),
        }
    }

    #[test]
    fn a_relative_read_only_path_in_a_list_is_rejected() {
        // The ban applies to every atom of a list-valued path key, not just scalars.
        let err = load(
            r#"
            sandbox repo-only { read_only "/usr" "etc/ssl" }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::RelativeSandboxPath { key, path, .. } => {
                assert_eq!(key, "read_only");
                assert_eq!(path, "etc/ssl");
            }
            other => panic!("expected relative-sandbox-path, got {other:?}"),
        }
    }

    #[test]
    fn absolute_sandbox_paths_load_cleanly() {
        // Absolute `read_only`/`read_write` paths pass the §4 ban.
        let cfg = load(
            r#"
            sandbox repo-only { network none; read_write "/repo"; read_only "/usr" "/etc/ssl" }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandboxes.len(), 1);
    }

    #[test]
    fn a_deferred_scratch_ref_is_not_measured_as_a_relative_path() {
        // `read_write "@{run:scratch_dir}"` survives the const pass as a
        // literal (a run-context key, late-bound at spawn), so the §4 absolute-path
        // check must SKIP it — it is legal-but-deferred, not a relative path. The load
        // succeeds; a composite `@{run:scratch_dir}/sub` form is tolerated the same way.
        let cfg = load(
            r#"
            sandbox scratch-rw { network none; read_write "@{run:scratch_dir}" "@{run:scratch_dir}/cache" }
            workflow w { in_sandbox scratch-rw { run_cmd "true" } }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandboxes.len(), 1);
    }

    #[test]
    fn a_valueless_sandbox_path_key_contributes_no_atoms() {
        // A `read_only`/`read_write` written as a bare flag (no value) carries no path
        // atoms, so the absolute-path ban has nothing to check and the config loads —
        // the `entry_atoms` no-value arm. (A flag policy is inert; the point here is
        // that it is not mistaken for a relative path.)
        let cfg = load(
            r#"
            sandbox repo-only { network none; read_only }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.sandboxes.len(), 1);
    }

    #[test]
    fn a_relative_service_work_dir_is_rejected() {
        // A declared relative `work_dir` has no well-defined anchor, so it is a
        // load-time fault naming the service and the offending path.
        let err = load(r#"service s { work_dir "rel/dir"; trigger interval { } }"#).unwrap_err();
        match err {
            ConfigError::RelativeServiceWorkDir { service, path, .. } => {
                assert_eq!(service, "s");
                assert_eq!(path, "rel/dir");
            }
            other => panic!("expected relative-service-work-dir, got {other:?}"),
        }
    }

    #[test]
    fn a_declared_dot_work_dir_is_rejected() {
        // An *explicit* `work_dir "."` faults — the rule keys on "was the key
        // declared", not on the value differing from the absent-key default `.`.
        let err = load(r#"service s { work_dir "."; trigger interval { } }"#).unwrap_err();
        match err {
            ConfigError::RelativeServiceWorkDir { service, path, .. } => {
                assert_eq!(service, "s");
                assert_eq!(path, ".");
            }
            other => panic!("expected relative-service-work-dir, got {other:?}"),
        }
    }

    #[test]
    fn an_absolute_work_dir_loads_cleanly() {
        // An absolute declared `work_dir` passes the absoluteness rule.
        let cfg = load(r#"service s { work_dir "/srv/app"; trigger interval { } }"#).unwrap();
        assert_eq!(cfg.services.len(), 1);
    }

    #[test]
    fn a_deferred_work_dir_is_not_measured_as_a_relative_path() {
        // The `work_dir` twin of `a_deferred_scratch_ref_is_not_measured_as_a_relative_path`:
        // a `@{run:scratch_dir}`/`@{run:name}` context ref survives the const pass as a
        // literal and the runner late-binds it per run, so measuring its absoluteness
        // here would spuriously fault a config that is legal. The bare and composite
        // forms both load.
        let cfg = load(
            "service a { work_dir \"@{run:scratch_dir}\"; trigger interval { } }\n\
             service b { work_dir \"/srv/w-@{run:name}\"; trigger interval { } }",
        )
        .unwrap();
        assert_eq!(cfg.services.len(), 2);
        // …and the exemption is scoped to the deferred token: an ordinary relative
        // `work_dir` still faults, unchanged.
        assert!(matches!(
            load(r#"service s { work_dir "rel/dir"; trigger interval { } }"#),
            Err(ConfigError::RelativeServiceWorkDir { .. })
        ));
    }

    #[test]
    fn a_relative_work_dir_reports_the_key_line() {
        // The fault points at the declared `work_dir` key token (line 2 here), not the
        // `service s {` header line (line 1).
        let err =
            load("service s {\n  work_dir \"rel/dir\"\n  trigger interval { }\n}\n").unwrap_err();
        match err {
            ConfigError::RelativeServiceWorkDir { line, .. } => assert_eq!(line, 2),
            other => panic!("expected relative-service-work-dir, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_sandbox_name_is_rejected() {
        // A sandbox shares the one flat top-level namespace: a repeated name is a
        // duplicate definition, exactly like any other kind (ADR-0008 §3).
        let err = load("sandbox repo-only { }\nsandbox repo-only { }\n").unwrap_err();
        match err {
            ConfigError::DuplicateDefinition { name, .. } => assert_eq!(name, "repo-only"),
            other => panic!("expected duplicate-definition, got {other:?}"),
        }
    }

    #[test]
    fn a_sandbox_name_colliding_with_another_kind_is_rejected() {
        // The namespace is cross-kind, so a sandbox sharing a workflow's name is a
        // duplicate definition (matching the established cross-kind rule).
        let err = load("workflow same { }\nsandbox same { }\n").unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateDefinition { .. }));
    }

    // --- service `sandbox NAME` property + widening lint (ADR-0015 §2, ADR-0011 §2) -

    /// Load a single in-memory main file, returning the config paired with its
    /// non-fatal warnings — the channel the widening lint rides on the Ok path.
    fn load_with_warnings(src: &str) -> Result<(Config, Vec<ConfigWarning>), ConfigError> {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load_with_warnings()
    }

    #[test]
    fn service_sandbox_property_carries_and_resolves() {
        // The whole-service `sandbox NAME` property lowers onto the Service and
        // resolves against a defined top-level sandbox — no warning, no fault.
        let (cfg, warnings) = load_with_warnings(
            r#"
            sandbox locked { network none }
            service s { trigger interval { } sandbox locked; run { run_cmd "true" } }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.services[0].sandbox.as_deref(), Some("locked"));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn unknown_service_sandbox_reference_is_rejected() {
        // A `sandbox NAME` naming no defined sandbox is the SAME `UnknownSandbox`
        // fault an `in_sandbox` step raises (the property is sugar over one).
        let err = load(
            r#"
            sandbox locked { network none }
            service s { trigger interval { } sandbox lockd; run { run_cmd "true" } }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownSandbox {
                name, suggestion, ..
            } => {
                assert_eq!(name, "lockd");
                assert_eq!(suggestion.as_deref(), Some("locked"));
            }
            other => panic!("expected unknown-sandbox, got {other:?}"),
        }
    }

    #[test]
    fn network_widening_warns_naming_both_scopes() {
        // Inner `network host` under outer `network none`: the meet's `min` keeps
        // `none`, so the wider inner value is dead — warn, naming both scopes.
        let (_, warnings) = load_with_warnings(
            r#"
            sandbox strict { network none }
            sandbox loose  { network host }
            workflow w { in_sandbox strict { in_sandbox loose { run_cmd "true" } } }
            "#,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        match &warnings[0] {
            ConfigWarning::SandboxWidening {
                inner, outer, axis, ..
            } => {
                assert_eq!(inner, "loose");
                assert_eq!(outer, "strict");
                assert_eq!(
                    *axis,
                    WideningAxis::Network {
                        inner: WideningNetwork::Host,
                        outer: WideningNetwork::None,
                    }
                );
            }
            other => panic!("expected sandbox-widening, got {other:?}"),
        }
    }

    #[test]
    fn fs_stricter_widening_warns() {
        // Inner `read_write "/x"` over outer `read_only "/x"`: the meet keeps `ro`.
        let (_, warnings) = load_with_warnings(
            r#"
            sandbox strict { read_only "/x" }
            sandbox loose  { read_write "/x" }
            workflow w { in_sandbox strict { in_sandbox loose { run_cmd "true" } } }
            "#,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        match &warnings[0] {
            ConfigWarning::SandboxWidening { axis, .. } => assert_eq!(
                *axis,
                WideningAxis::Fs {
                    path: PathBuf::from("/x"),
                    inner: WideningFs::ReadWrite,
                    outer: Some(WideningFs::ReadOnly),
                }
            ),
            other => panic!("expected sandbox-widening, got {other:?}"),
        }
    }

    #[test]
    fn fs_disjoint_widening_warns_lockout() {
        // Inner grants `/b` that the outer (`/a` only) does not cover: the meet drops
        // `/b` to none — the accidental-lockout footgun, `outer: None`.
        let (_, warnings) = load_with_warnings(
            r#"
            sandbox strict { read_write "/a" }
            sandbox loose  { read_write "/b" }
            workflow w { in_sandbox strict { in_sandbox loose { run_cmd "true" } } }
            "#,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        match &warnings[0] {
            ConfigWarning::SandboxWidening { axis, .. } => assert_eq!(
                *axis,
                WideningAxis::Fs {
                    path: PathBuf::from("/b"),
                    inner: WideningFs::ReadWrite,
                    outer: None,
                }
            ),
            other => panic!("expected sandbox-widening, got {other:?}"),
        }
    }

    #[test]
    fn tightening_or_matching_does_not_warn() {
        // Inner `network none` under outer `host` (tighten), and inner `read_only
        // "/x/y"` under outer `read_write "/x"` (narrower path + tighter mode) ⇒
        // zero warnings.
        let (_, warnings) = load_with_warnings(
            r#"
            sandbox wide   { network host; read_write "/x" }
            sandbox narrow { network none; read_only "/x/y" }
            workflow w { in_sandbox wide { in_sandbox narrow { run_cmd "true" } } }
            "#,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn an_unset_axis_is_never_a_widening() {
        // Inner sets only fs under an outer that sets only network: neither axis is
        // constrained by the enclosing scope, so nothing widens.
        let (_, warnings) = load_with_warnings(
            r#"
            sandbox netonly { network none }
            sandbox fsonly  { read_write "/x" }
            workflow w { in_sandbox netonly { in_sandbox fsonly { run_cmd "true" } } }
            "#,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn service_sandbox_property_acts_as_the_outermost_scope() {
        // The service `sandbox` property seeds the outermost scope, so a body's
        // inner `in_sandbox` widening against it warns — proving the property composes
        // exactly as a hand-written outer `in_sandbox` would.
        let (_, warnings) = load_with_warnings(
            r#"
            sandbox strict { network none }
            sandbox loose  { network host }
            service s {
              trigger interval { }
              sandbox strict
              run { in_sandbox loose { run_cmd "true" } }
            }
            "#,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        match &warnings[0] {
            ConfigWarning::SandboxWidening { inner, outer, .. } => {
                assert_eq!(inner, "loose");
                assert_eq!(outer, "strict");
            }
            other => panic!("expected sandbox-widening, got {other:?}"),
        }
    }

    /// One config body in two spellings: flat, and with every **definition** qualified
    /// into namespace `ns` while every **reference** stays a bare local name (ADR-0072
    /// §3 resolves it local-first). `ns` empty renders the flat form. The two differ
    /// only in the name literals, so the warnings they raise must match once the
    /// `"{ns}::"` prefix is stripped — the shared fixture behind the parity assertion
    /// below.
    ///
    /// Deliberately not a one-warning toy: three sandboxes covering all three widening
    /// shapes (network, stricter-fs, disjoint-fs), reached from a workflow's nested
    /// `in_sandbox` chain *and* from a service whose `sandbox` property seeds the
    /// outermost scope across all three lifecycle bodies.
    fn widening_fixture(ns: &str) -> String {
        let q = |name: &str| {
            if ns.is_empty() {
                name.to_string()
            } else {
                format!("{ns}::{name}")
            }
        };
        format!(
            r#"
            sandbox {strict} {{
              network none
              read_only "/srv/data"
            }}
            sandbox {loose} {{
              network host
              read_write "/srv/data"
            }}
            sandbox {elsewhere} {{
              read_write "/var/tmp/scratch"
            }}
            workflow {deploy} {{
              in_sandbox strict {{
                in_sandbox loose {{ run_cmd "ship" }}
                in_sandbox elsewhere {{ run_cmd "stage" }}
              }}
            }}
            service {nightly} {{
              trigger interval {{ }}
              sandbox strict
              init {{ in_sandbox elsewhere {{ run_cmd "warm" }} }}
              run {{ in_sandbox loose {{ run_cmd "backup" }} }}
              cleanup {{ in_sandbox elsewhere {{ run_cmd "sweep" }} }}
            }}
            "#,
            strict = q("strict"),
            loose = q("loose"),
            elsewhere = q("elsewhere"),
            deploy = q("deploy"),
            nightly = q("nightly"),
        )
    }

    #[test]
    fn the_widening_lint_reads_namespaced_and_flat_configs_alike() {
        // The lint resolves an `in_sandbox`/`sandbox` reference through the same walk
        // `resolve_step_refs` does, so a namespaced config raises exactly
        // the warnings its de-namespaced twin does. Before the fix the namespaced form
        // resolved nothing (a flat `name ==` compare against qualified definitions) and
        // silently lost every widening warning.
        let warn = |ns: &str| -> Vec<ConfigWarning> {
            let (_, warnings) = load_with_warnings(&widening_fixture(ns)).expect("valid config");
            warnings
        };
        // Namespacing shows up in the rendered names, so the parity compare de-qualifies.
        let render = |warnings: &[ConfigWarning]| -> Vec<String> {
            warnings
                .iter()
                .map(|w| w.to_string().replace("ops::", ""))
                .collect()
        };
        let flat = warn("");
        // Discriminate on the variant, not on a body needle. The widening bodies now open
        // on ``Sandbox `…` ``, which `SandboxOmitsScratch` also opens on — and this very
        // fixture raises three of those on the **validate** surface
        // (`warn_unnamed_scratch_sandbox`), just not through this run-path helper. A prose
        // needle would therefore stop biting the day the helper is repointed; the variant
        // cannot be confused.
        assert!(
            flat.iter()
                .filter(|w| matches!(w, ConfigWarning::SandboxWidening { .. }))
                .count()
                >= 3,
            "the fixture must exercise every widening shape: {flat:?}"
        );
        assert_eq!(render(&warn("ops")), render(&flat));
    }

    // --- break inside in_parallel (ADR-0009 §5/§11) ----------------------------

    #[test]
    fn break_directly_inside_in_parallel_is_a_load_time_error_with_its_line() {
        // A `break` lexically inside an `in_parallel` body with no enclosing
        // `times` *within* it would escape the parallel boundary — incoherent, so
        // it is a load-time fault carrying the break's source line (§5).
        let err = load("workflow w {\n  in_parallel {\n    break\n  }\n}\n").unwrap_err();
        match err {
            ConfigError::BreakEscapesParallel { line } => assert_eq!(line, 3),
            other => panic!("expected break-escapes-parallel, got {other:?}"),
        }
    }

    #[test]
    fn break_inside_a_times_inside_in_parallel_is_accepted() {
        // §11: a `times` *inside* the parallel is a legitimate enclosing loop, so
        // a `break` within it targets that loop and is fine — the check scopes to
        // the nearest enclosing loop, NOT the whole parallel subtree.
        let cfg = load(
            r#"
            workflow w {
              in_parallel {
                times 3 {
                  run_cmd "try"
                  if run_cmd "test ok" { break }
                }
              }
            }
            "#,
        )
        .unwrap();
        // It loaded: the nested `break` was accepted.
        assert_eq!(cfg.workflows[0].steps.len(), 1);
    }

    #[test]
    fn break_under_an_if_inside_in_parallel_still_escapes() {
        // An `if`/`worktree` body does not introduce a loop, so a `break` nested
        // under one but still inside the parallel (with no `times` between) is the
        // same escaping fault — the predicate carries through non-loop bodies.
        let err = load(
            r#"
            workflow w {
              in_parallel {
                if run_cmd "cond" { break }
              }
            }
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::BreakEscapesParallel { .. }));
    }

    #[test]
    fn break_outside_any_parallel_is_not_this_fault() {
        // A bare `break` outside any parallel is NOT rejected here: the
        // "break outside a times" rule is a separate, still-deferred check. This
        // rule fires only for a break escaping a parallel boundary.
        let cfg = load("workflow w {\n  break\n}\n").unwrap();
        assert_eq!(cfg.workflows[0].steps.len(), 1);
    }

    // --- env / in_env binding validation (ADR-0023) ----------------------------

    #[test]
    fn bad_env_name_faults() {
        // A malformed variable name (a leading digit) in a service `env` block is a
        // load-time fault naming the offending key.
        let err = load(
            r#"
            service s {
              trigger interval { }
              env { 1bad "x" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::BadEnvName { name, .. } => assert_eq!(name, "1bad"),
            other => panic!("expected bad-env-name, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_env_key_in_block_faults() {
        // Two literal bindings of the same name in one block collide.
        let err = load(
            r#"
            service s {
              trigger interval { }
              env { FOO "a"; FOO "b" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateEnvKey { name, .. } => assert_eq!(name, "FOO"),
            other => panic!("expected duplicate-env-key, got {other:?}"),
        }
    }

    /// The two `env` duplicate rules are distinct and do not collide: a repeated
    /// *binding name* inside one block stays a `DuplicateEnvKey` naming the
    /// variable, while a repeated `env` **block** is a `DuplicateBlock` naming the
    /// property — the second block used to delete the first's bindings in silence.
    #[test]
    fn a_repeated_env_name_is_a_key_fault_while_a_repeated_env_block_is_a_property_fault() {
        let inside_one_block = load(
            r#"
            service media-ingest {
              trigger interval { every "1h" }
              env {
                TOKEN "first"
                MEDIA_LABEL "媒体 ✓ ingest"
                TOKEN "second"
              }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match inside_one_block {
            ConfigError::DuplicateEnvKey { name, .. } => assert_eq!(name, "TOKEN"),
            other => panic!("expected DuplicateEnvKey, got {other:?}"),
        }

        let across_two_blocks = load(
            r#"
            service media-ingest {
              trigger interval { every "1h" }
              env { TOKEN "first" }
              env { MEDIA_LABEL "媒体 ✓ ingest" }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match across_two_blocks {
            ConfigError::DuplicateBlock { keyword, name, .. } => {
                assert_eq!((keyword.as_str(), name.as_str()), ("env", "media-ingest"));
            }
            other => panic!("expected DuplicateBlock, got {other:?}"),
        }
    }

    #[test]
    fn empty_env_block_is_allowed() {
        // An empty `env`/`in_env` block is a no-op, not a fault.
        let cfg = load(
            r#"
            service s {
              trigger interval { }
              env { }
              run { in_env { } { run_cmd "true" } }
            }
            "#,
        )
        .unwrap();
        assert!(cfg.services[0].env.is_empty());
    }

    #[test]
    fn nested_in_env_bindings_are_validated() {
        // The walk reaches `in_env` bindings nested inside other wrappers (here a
        // `times` in a workflow body): a duplicate there still faults.
        let err = load(
            r#"
            workflow w {
              times 2 {
                in_env { BAR "a"; BAR "b" } { run_cmd "x" }
              }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateEnvKey { name, .. } => assert_eq!(name, "BAR"),
            other => panic!("expected duplicate-env-key, got {other:?}"),
        }
    }

    #[test]
    fn break_escaping_parallel_in_a_service_body_is_rejected() {
        // The walk covers service `on_trigger`, not just named workflows.
        let err = load(
            r#"
            service s {
              trigger interval { }
              run {
                in_parallel { break }
              }
            }
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::BreakEscapesParallel { .. }));
    }

    // ---- runs_dir: the process-global run-root directive ---------------------------

    /// The `runs_dir` path is stored on `Config.runs_dir == Some({ value, line })`
    /// carrying the path verbatim and the directive's source line; an omitted
    /// directive leaves it `None` (the app resolves the home default).
    #[test]
    fn runs_dir_stores_the_path_and_line() {
        let cfg = load("runs_dir \"/var/lib/afkd/runs\"\n").unwrap();
        let sel = cfg.runs_dir.expect("the directive is stored as Some");
        assert_eq!(sel.value, "/var/lib/afkd/runs");
        assert_eq!(sel.line, 1, "the directive is on line 1");
        // A directive below other content carries its actual line.
        let cfg = load("workflow w { break }\nruns_dir \"/runs\"\n").unwrap();
        assert_eq!(cfg.runs_dir.unwrap().line, 2);
        // Omitted ⇒ None.
        assert!(load("workflow w { break }\n").unwrap().runs_dir.is_none());
    }

    /// The value may be written bare or quoted — both spellings parse to the same
    /// stored path, like every other top-level scalar directive.
    #[test]
    fn runs_dir_accepts_bare_or_quoted() {
        let bare = load("runs_dir /srv/runs\n").unwrap();
        let quoted = load("runs_dir \"/srv/runs\"\n").unwrap();
        assert_eq!(bare.runs_dir.unwrap().value, "/srv/runs");
        assert_eq!(quoted.runs_dir.unwrap().value, "/srv/runs");
    }

    /// A bare `runs_dir` with no value (newline/EOF) is an `UnexpectedTopLevel`
    /// grammar fault, so no empty-value item reaches the app.
    #[test]
    fn missing_runs_dir_value_is_rejected() {
        for src in ["runs_dir\n", "runs_dir"] {
            let err = load(src).unwrap_err();
            assert!(
                matches!(err, ConfigError::UnexpectedTopLevel { ref word, .. } if word == "runs_dir"),
                "expected UnexpectedTopLevel for {src:?}, got {err:?}"
            );
        }
    }

    /// Two directives — in one file, or one pulled in via an `include` — are a hard
    /// `DuplicateRunsDir` naming the two source lines, not a silent override.
    #[test]
    fn duplicate_runs_dir_is_rejected() {
        let err = load("runs_dir /a\nruns_dir /b\n").unwrap_err();
        match err {
            ConfigError::DuplicateRunsDir {
                first_line,
                second_line,
            } => {
                assert_eq!(first_line, 1);
                assert_eq!(second_line, 2);
            }
            other => panic!("expected DuplicateRunsDir, got {other:?}"),
        }
        // The duplicate spans files: one in the root, one in an included file.
        let loader = MemoryLoader::new()
            .with("afkd.conf", "runs_dir /a\ninclude \"more.conf\"\n")
            .with("more.conf", "runs_dir /b\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateRunsDir { .. }));
    }

    /// The value is const-substituted like a `work_dir`, so an `@{HOME}` reference is
    /// resolved (not left literal) before the app anchors runs on it — the ordering
    /// pin (substitution runs pre-collapse on the `RawConfig`).
    #[test]
    fn runs_dir_substitutes_const_references() {
        let cfg = load("const HOME \"/home/x\"\nruns_dir \"@{HOME}/runs\"\n").unwrap();
        assert_eq!(cfg.runs_dir.unwrap().value, "/home/x/runs");
    }

    // ---- bind / top: the process-global client/server settings blocks (ADR-0060) ---

    /// The host `bind { … }` and client `top { … }` blocks store their body as an
    /// opaque `SettingsTree` on `Config.bind`/`Config.top == Some({ settings, line })`,
    /// carrying the authored keys/values verbatim and the block's source line.
    #[test]
    fn bind_and_top_store_opaque_settings_and_line() {
        let cfg = load(
            "bind { listen \"0.0.0.0:8787\" }\n\
             top { endpoint \"host:9000\" }\n",
        )
        .unwrap();
        let bind = cfg.bind.expect("the bind block is stored as Some");
        assert_eq!(bind.settings.scalar("listen").unwrap(), "0.0.0.0:8787");
        assert_eq!(bind.line, 1, "the bind block is on line 1");
        let top = cfg.top.expect("the top block is stored as Some");
        assert_eq!(top.settings.scalar("endpoint").unwrap(), "host:9000");
        assert_eq!(top.line, 2, "the top block is on line 2");
        // A block below other content carries its actual source line.
        let cfg = load("workflow w { break }\nbind { listen \"h:1\" }\n").unwrap();
        assert_eq!(cfg.bind.unwrap().line, 2);
    }

    /// Config-core recognizes no key inside a `bind`/`top` block — the wiring layer
    /// reads `listen`/`endpoint`/`password` later — so an arbitrary key parses and is
    /// stored opaquely, exactly the trigger/sandbox stance.
    #[test]
    fn bind_accepts_unknown_keys_opaquely() {
        let cfg = load("bind { whatever \"x\" }\n").unwrap();
        assert_eq!(cfg.bind.unwrap().settings.scalar("whatever").unwrap(), "x");
    }

    /// An empty `bind { }` / `top { }` block is well-formed (the uniform settings
    /// grammar accepts a zero-entry block) and stores an empty settings tree —
    /// required-key meaning is a wiring concern.
    #[test]
    fn empty_bind_and_top_blocks_are_valid() {
        let cfg = load("bind { }\ntop { }\n").unwrap();
        assert!(cfg.bind.expect("stored as Some").settings.is_empty());
        assert!(cfg.top.expect("stored as Some").settings.is_empty());
    }

    /// Omitted blocks leave `Config.bind`/`Config.top` as `None`.
    #[test]
    fn omitted_bind_and_top_are_none() {
        let cfg = load("workflow w { break }\n").unwrap();
        assert!(cfg.bind.is_none());
        assert!(cfg.top.is_none());
    }

    /// Two `bind` blocks — in one file, or one pulled in via an `include` — are a hard
    /// `DuplicateBind` naming the two source lines, not a silent override (the server
    /// binds one address). Mirrors `duplicate_runs_dir_is_rejected`.
    #[test]
    fn duplicate_bind_is_rejected() {
        let err = load("bind { }\nbind { }\n").unwrap_err();
        match err {
            ConfigError::DuplicateBind {
                first_line,
                second_line,
            } => {
                assert_eq!(first_line, 1);
                assert_eq!(second_line, 2);
            }
            other => panic!("expected DuplicateBind, got {other:?}"),
        }
    }

    /// The `top` twin of [`duplicate_bind_is_rejected`].
    #[test]
    fn duplicate_top_is_rejected() {
        let err = load("top { }\ntop { }\n").unwrap_err();
        match err {
            ConfigError::DuplicateTop {
                first_line,
                second_line,
            } => {
                assert_eq!(first_line, 1);
                assert_eq!(second_line, 2);
            }
            other => panic!("expected DuplicateTop, got {other:?}"),
        }
    }

    /// The duplicate collapse spans the whole include graph: one `bind` in the root
    /// and one in an included file is still a `DuplicateBind`.
    #[test]
    fn duplicate_bind_across_include_is_rejected() {
        let loader = MemoryLoader::new()
            .with("afkd.conf", "bind { }\ninclude \"more.conf\"\n")
            .with("more.conf", "bind { }\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateBind { .. }));
    }

    /// The block body is a settings tree substituted like a sandbox policy, so a
    /// `@const` reference inside `bind`/`top` resolves (not left literal) — this is the
    /// same seam the ADR's `password @{env:AFKD_TOP_PASSWORD}` rides.
    #[test]
    fn bind_substitutes_const_references() {
        let cfg = load("const PW \"secret\"\nbind { password @PW }\n").unwrap();
        assert_eq!(
            cfg.bind.unwrap().settings.scalar("password").unwrap(),
            "secret"
        );
    }

    // --- `bind { password none }`: the deliberate-open sentinel (ADR-0060 §6) --------

    /// The bare-word `password none` is the opt-out sentinel: it sets
    /// `BindSetting::password_none` and pushes **no** `password` entry, so nothing
    /// downstream can read the sentinel back as a literal password of that text. The
    /// rest of the block is untouched — a realistic `listen` on a routable address
    /// still parses, and a sibling key after the sentinel still lands.
    #[test]
    fn bare_password_none_is_the_open_sentinel() {
        let cfg =
            load("bind {\n  listen \"198.51.100.4:7777\"\n  password none\n  whatever \"x\"\n}\n")
                .unwrap();
        let bind = cfg.bind.expect("the bind block is stored as Some");
        assert!(bind.password_none, "the bare word is the sentinel");
        assert_eq!(
            bind.settings.opt_scalar("password"),
            None,
            "the sentinel pushes no entry, so it can never read as the literal `none`"
        );
        assert_eq!(bind.settings.scalar("listen").unwrap(), "198.51.100.4:7777");
        assert_eq!(bind.settings.scalar("whatever").unwrap(), "x");
        // The inline `;` separator spelling is the same sentinel.
        let cfg = load("bind { listen \"127.0.0.1:8787\"; password none }\n").unwrap();
        assert!(cfg.bind.unwrap().password_none);
    }

    /// Quotedness is load-bearing here (the sole DSL seam where it decides meaning): a
    /// quoted `password "none"` is a literal four-letter password, not the sentinel.
    #[test]
    fn quoted_password_none_is_a_literal() {
        let cfg = load("bind {\n  listen \"127.0.0.1:8787\"\n  password \"none\"\n}\n").unwrap();
        let bind = cfg.bind.unwrap();
        assert!(!bind.password_none, "a quoted value is never the sentinel");
        assert_eq!(bind.settings.scalar("password").unwrap(), "none");
    }

    /// An interpolation can never *produce* the sentinel: the decision is made at parse
    /// time, before the const/env substitution pass rewrites values. Both a `@CONST`
    /// spelling of `none` and an `@{env:…}` one stay literal passwords.
    #[test]
    fn an_interpolated_none_is_a_literal_password() {
        let cfg =
            load("const PW \"none\"\nbind { listen \"127.0.0.1:8787\"\n password @PW }\n").unwrap();
        let bind = cfg.bind.unwrap();
        assert!(
            !bind.password_none,
            "a @const reference is not the sentinel"
        );
        assert_eq!(bind.settings.scalar("password").unwrap(), "none");

        std::env::set_var("AFKD_TEST_OPEN_BIND_PW", "none");
        let cfg = load(
            "bind {\n  listen \"127.0.0.1:8787\"\n  password \"@{env:AFKD_TEST_OPEN_BIND_PW}\"\n}\n",
        )
        .unwrap();
        let bind = cfg.bind.unwrap();
        assert!(
            !bind.password_none,
            "an @{{env:…}} value is not the sentinel"
        );
        assert_eq!(bind.settings.scalar("password").unwrap(), "none");
        std::env::remove_var("AFKD_TEST_OPEN_BIND_PW");
    }

    /// Only a *lone* bare `none` is the sentinel. A longer atom run, a nested block, and
    /// a different bare word all fall through to the generic value read untouched — so a
    /// half-written or mistyped edit can never silently open the endpoint.
    #[test]
    fn a_non_lone_bare_none_is_not_the_sentinel() {
        // `password none extra` is a two-atom List value, not the sentinel.
        let cfg = load("bind { listen \"127.0.0.1:8787\"\n password none extra }\n").unwrap();
        let bind = cfg.bind.unwrap();
        assert!(!bind.password_none);
        assert!(
            bind.settings.opt_scalar("password").is_none(),
            "a two-atom value is a List, not a Scalar"
        );
        // A nested block after the word is likewise the generic path.
        let cfg = load("bind { listen \"127.0.0.1:8787\"\n password none { a \"b\" } }\n").unwrap();
        assert!(!cfg.bind.unwrap().password_none);
        // A different bare word is an ordinary scalar password.
        let cfg = load("bind { listen \"127.0.0.1:8787\"\n password hunter2 }\n").unwrap();
        let bind = cfg.bind.unwrap();
        assert!(!bind.password_none);
        assert_eq!(bind.settings.scalar("password").unwrap(), "hunter2");
    }

    /// The sentinel is `bind`-only and top-level-only: the client `top { … }` block and a
    /// **nested** block inside `bind` both read `password none` as an ordinary value, so
    /// the parameter never leaks into the generic settings grammar every other block uses.
    #[test]
    fn the_sentinel_is_scoped_to_the_bind_block_top_level() {
        let cfg = load("top { endpoint \"host:9000\"\n password none }\n").unwrap();
        let top = cfg.top.expect("the top block is stored as Some");
        assert_eq!(
            top.settings.scalar("password").unwrap(),
            "none",
            "a client `password none` is a literal, not an opt-out"
        );
        let cfg = load("bind { listen \"127.0.0.1:8787\"\n nested { password none } }\n").unwrap();
        let bind = cfg.bind.unwrap();
        assert!(
            !bind.password_none,
            "a nested block does not opt the bind out"
        );
        let nested = bind.settings.block("nested").expect("the nested block");
        assert_eq!(nested.scalar("password").unwrap(), "none");
    }

    /// The opt-out is legal and loads `✓`, but never silently: it raises exactly one
    /// `UnauthenticatedBind` warning, located at the `bind` keyword line and stamped with
    /// the source file. Address-blind by design — this fires for a loopback `listen` too;
    /// naming a non-loopback address is the daemon's startup line, which has the parsed
    /// `SocketAddr`.
    #[test]
    fn an_open_bind_warns() {
        let (cfg, warnings) = load_with_warnings(
            "service s { trigger interval { every 1h }\nrun { run_cmd \"true\" } }\n\
             bind {\n  listen \"198.51.100.4:7777\"\n  password none\n}\n",
        )
        .unwrap();
        assert!(cfg.bind.expect("the bind block loaded").password_none);
        let open: Vec<&ConfigWarning> = warnings
            .iter()
            .filter(|w| matches!(w, ConfigWarning::UnauthenticatedBind { .. }))
            .collect();
        assert_eq!(open.len(), 1, "exactly one warning, got {warnings:?}");
        match open[0] {
            ConfigWarning::UnauthenticatedBind { line, file } => {
                assert_eq!(*line, 3, "located at the `bind` keyword line");
                assert_eq!(file.to_string_lossy(), "afkd.conf");
            }
            other => panic!("expected UnauthenticatedBind, got {other:?}"),
        }
    }

    /// The mirror: a password-ful `bind` — and a config with no `bind` at all — raise no
    /// open-endpoint warning, so a gated endpoint's output is byte-for-byte unchanged.
    #[test]
    fn a_gated_bind_does_not_warn() {
        for src in [
            "bind {\n  listen \"127.0.0.1:8787\"\n  password \"s3cret\"\n}\n",
            "bind {\n  listen \"127.0.0.1:8787\"\n}\n",
            "workflow w { break }\n",
        ] {
            let (_cfg, warnings) = load_with_warnings(src).unwrap();
            assert!(
                !warnings
                    .iter()
                    .any(|w| matches!(w, ConfigWarning::UnauthenticatedBind { .. })),
                "no open-bind warning for {src:?}, got {warnings:?}"
            );
        }
    }

    /// The `{ }` block is required: a bare `bind`/`top` with no brace faults through
    /// the existing shape faults (`UnclosedBlock` at EOF, `UnexpectedBrace` before a
    /// stray token) — no new variant, no swallowing.
    #[test]
    fn bind_without_block_faults() {
        // EOF right after the keyword ⇒ the `UnclosedBlock` missing-brace fault.
        let err = load("bind\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnclosedBlock { .. }),
            "expected UnclosedBlock, got {err:?}"
        );
        // A non-brace operand ⇒ `UnexpectedBrace` (the "expected `{`" shape fault).
        let err = load("bind foo\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::UnexpectedBrace { .. }),
            "expected UnexpectedBrace, got {err:?}"
        );
    }

    // --- the collecting `validate` surface (`load_collecting`) ------------------

    /// Drive the collecting load over a single in-memory main file.
    fn collect(src: &str) -> crate::LoadOutcome {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load_collecting()
    }

    /// Whether the outcome carries a finding matching `pred`.
    fn has_error(outcome: &crate::LoadOutcome, pred: impl Fn(&ConfigError) -> bool) -> bool {
        outcome.errors.iter().any(|f| pred(&f.error))
    }

    #[test]
    fn collecting_accumulates_multiple_independent_semantic_errors() {
        // AC H: a triggerless service (core semantic) and an empty sandbox (the matrix)
        // both surface in ONE run — not first-`Err`. The config does not lower.
        let outcome = collect(
            "service a { run { } }\n\
             sandbox x { }\n",
        );
        assert!(outcome.config.is_none());
        assert!(!outcome.stopped_early);
        assert!(has_error(&outcome, |e| matches!(
            e,
            ConfigError::ServiceWithoutTrigger { .. }
        )));
        assert!(has_error(&outcome, |e| matches!(
            e,
            ConfigError::EmptySandbox { .. }
        )));
        assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
    }

    #[test]
    fn collecting_service_without_trigger_carries_its_line() {
        // AC E: `ServiceWithoutTrigger` surfaces its line via the finding's location.
        let outcome = collect("\nservice s { run { } }\n");
        let finding = outcome
            .errors
            .iter()
            .find(|f| matches!(f.error, ConfigError::ServiceWithoutTrigger { .. }))
            .expect("a service-without-trigger finding");
        assert_eq!(finding.location(), "afkd.conf:2");
    }

    #[test]
    fn collecting_missing_run_and_worker_blocks_are_errors() {
        // AC F: a service with no run body and an agent with no worker block are each a
        // `MissingRequiredBlock` on the validate surface.
        let svc = collect("service s { trigger interval { } }\n");
        assert!(has_error(&svc, |e| matches!(
            e,
            ConfigError::MissingRequiredBlock { block: "run", .. }
        )));
        let ag = collect("agent a { }\n");
        assert!(has_error(&ag, |e| matches!(
            e,
            ConfigError::MissingRequiredBlock {
                block: "worker",
                ..
            }
        )));
    }

    #[test]
    fn collecting_an_empty_but_written_block_satisfies_the_requirement() {
        // The D1 distinction: an empty-but-*written* `run { }` / bare `worker`
        // does NOT fire `MissingRequiredBlock` — only a wholly-absent block does.
        for src in [
            "service s { trigger interval { } run { } }\n",
            "agent a { worker }\n",
            "agent a { worker k { } }\n",
        ] {
            let outcome = collect(src);
            assert!(
                !has_error(&outcome, |e| matches!(
                    e,
                    ConfigError::MissingRequiredBlock { .. }
                )),
                "an empty-but-written block must not fault: {src:?} ⇒ {:?}",
                outcome.errors,
            );
        }
    }

    #[test]
    fn collecting_empty_sandbox_is_an_error_but_a_stated_policy_is_not() {
        assert!(has_error(&collect("sandbox x { }\n"), |e| matches!(
            e,
            ConfigError::EmptySandbox { .. }
        )));
        // A sandbox that states any axis is fine.
        assert!(!has_error(
            &collect("sandbox x { network none }\n"),
            |e| matches!(e, ConfigError::EmptySandbox { .. })
        ));
    }

    #[test]
    fn collecting_empty_workflow_is_a_warning_not_a_fault() {
        // AC F: an empty workflow is a NUDGE — a warning, so the config still lowers and
        // the run stays valid (no error).
        let outcome = collect("workflow w { }\n");
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert!(outcome.config.is_some());
        assert!(outcome
            .warnings
            .iter()
            .any(|w| matches!(w, ConfigWarning::EmptyWorkflow { .. })));
    }

    #[test]
    fn collecting_warns_a_sandbox_that_omits_scratch_but_stays_valid() {
        // A sandbox that does NOT name the run scratch dir gets exactly one non-fatal
        // `SandboxOmitsScratch` nudge — the config still lowers, because a sandbox that
        // never touches scratch is legitimate; only a step that writes there fails, at
        // run time. Naming scratch explicitly suppresses the nudge.
        let omitting = collect(
            "sandbox repo-only { network none; read_write \"/repo\" }\n\
             workflow w { in_sandbox repo-only { run_cmd \"true\" } }\n",
        );
        assert!(omitting.errors.is_empty(), "{:?}", omitting.errors);
        assert!(
            omitting.config.is_some(),
            "still valid (the nudge is non-fatal)"
        );
        let nudges: Vec<_> = omitting
            .warnings
            .iter()
            .filter(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. }))
            .collect();
        assert_eq!(
            nudges.len(),
            1,
            "exactly one nudge: {:?}",
            omitting.warnings
        );

        let naming = collect(
            "sandbox repo-only { network none; read_write \"/repo\" \"@{run:scratch_dir}\" }\n\
             workflow w { in_sandbox repo-only { run_cmd \"true\" } }\n",
        );
        assert!(naming.config.is_some());
        assert!(
            !naming
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. })),
            "naming scratch suppresses the nudge: {:?}",
            naming.warnings
        );
    }

    #[test]
    fn a_paused_lane_loads_and_earns_a_nudge() {
        // `queue X { parallelism 0 }` is a **pause**, not a fault — the config
        // lowers, `errors` is empty (which is what the `validate` surface keys its exit
        // code on), and exactly one non-fatal `PausedQueue` nudge names the lane. Sited
        // at the DECLARATION's own line and file: the fixture writes the bag two lines
        // below the header and pushes the lane past the first service, the shape
        // `queue_parallelism_out_of_range_is_rejected_at_the_declaration` uses, so
        // neither address can pass by accident.
        let paused = collect(
            "service bosse { queue 媒体-lane; trigger interval { every 1h } \
             run { run_cmd \"x\" } }\n\
             queue 媒体-lane {\n  parallelism 0\n}\n",
        );
        assert!(paused.errors.is_empty(), "{:?}", paused.errors);
        assert!(
            paused.config.is_some(),
            "a paused lane still lowers (the nudge is non-fatal)"
        );
        let nudges: Vec<_> = paused
            .warnings
            .iter()
            .filter_map(|w| match w {
                ConfigWarning::PausedQueue { queue, line, file } => {
                    Some((queue.as_str(), *line, file.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            nudges,
            vec![("媒体-lane", 2, PathBuf::from("afkd.conf"))],
            "exactly one nudge, at the declaration: {:?}",
            paused.warnings
        );
        // The lane really is paused in the lowered config — the nudge is not the whole
        // of the change.
        assert_eq!(paused.config.as_ref().unwrap().queues[0].parallelism, 0);

        // A lane of one is not paused, so it earns nothing.
        let running = collect(
            "service bosse { queue 媒体-lane; trigger interval { every 1h } \
             run { run_cmd \"x\" } }\n\
             queue 媒体-lane {\n  parallelism 1\n}\n",
        );
        assert!(
            !running
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::PausedQueue { .. })),
            "a lane of one is not a pause: {:?}",
            running.warnings
        );
    }

    /// A claim-bearing `instances auto` pool on the lane `媒体::lane`, declared as
    /// `queue 媒体::lane{lane_decl}` from line 1. Under a one-line `lane_decl` the service
    /// header sits on line 4, below a blank line and a comment, and its `queue` key on line
    /// 6, so neither the lane's line nor the key's can pass for the header. The lane is written unqualified and resolves
    /// across the namespace. `sizing` is the `instances` operand.
    fn pool_on(lane_decl: &str, sizing: &str) -> String {
        format!(
            "queue 媒体::lane{lane_decl}\n\n# the discuss pool — elastic\n\
             service 媒体::bosse {{\n  instances {sizing}\n  queue lane\n  \
             trigger kanban {{\n    pick_from \"Up for Grabs — 媒体\"\n  }}\n  \
             run {{ run_cmd \"true\" }}\n}}\n"
        )
    }

    /// The `AutoInstancesOnQueue` rows of an outcome, as `(service, queue, line, file)`.
    fn pool_nudges(outcome: &crate::LoadOutcome) -> Vec<(String, String, usize, PathBuf)> {
        outcome
            .warnings
            .iter()
            .filter_map(|w| match w {
                ConfigWarning::AutoInstancesOnQueue {
                    service,
                    queue,
                    line,
                    file,
                } => Some((service.clone(), queue.clone(), *line, file.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_auto_pool_on_a_lane_of_one_warns_at_the_service_header() {
        // A lane declared at one serializes the pool's copies, so the pool buys no
        // capacity: one non-fatal nudge, at the service's header in its own file, naming
        // the resolved lane.
        let outcome = collect(&pool_on(" { parallelism 1 }", "auto"));
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert!(outcome.config.is_some(), "the nudge is non-fatal");
        assert_eq!(
            pool_nudges(&outcome),
            vec![(
                "媒体::bosse".to_string(),
                "媒体::lane".to_string(),
                4,
                PathBuf::from("afkd.conf"),
            )],
            "{:?}",
            outcome.warnings
        );
        let nudge = outcome
            .warnings
            .iter()
            .find(|w| matches!(w, ConfigWarning::AutoInstancesOnQueue { .. }))
            .unwrap();
        assert_eq!(nudge.location(), "afkd.conf:4");
        assert!(nudge.card_body().contains("the lane serializes the copies"));

        // A fixed count expands at load and leaves no pool behind, so it earns nothing.
        let fixed = collect(&pool_on(" { parallelism 1 }", "3"));
        assert!(fixed.errors.is_empty(), "{:?}", fixed.errors);
        assert_eq!(pool_nudges(&fixed), vec![], "{:?}", fixed.warnings);
    }

    #[test]
    fn an_auto_pool_on_a_bare_lane_warns() {
        // A bare `queue NAME` and an empty block both declare a lane of one.
        for decl in ["", " { }"] {
            let outcome = collect(&pool_on(decl, "auto"));
            assert!(outcome.errors.is_empty(), "{decl:?}: {:?}", outcome.errors);
            assert_eq!(
                pool_nudges(&outcome).len(),
                1,
                "{decl:?}: {:?}",
                outcome.warnings
            );
        }
    }

    #[test]
    fn an_auto_pool_on_a_paused_lane_earns_only_the_pause_nudge() {
        // A lane declared `0` is a hold the operator opens at run time, not a narrow
        // lane: the pool waits at its base until then, so the pool nudge would be false.
        // The lane's own `PausedQueue` nudge still names it.
        let outcome = collect(&pool_on(" {\n  parallelism 0\n}", "auto"));
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(pool_nudges(&outcome), vec![], "{:?}", outcome.warnings);
        let paused: Vec<&str> = outcome
            .warnings
            .iter()
            .filter_map(|w| match w {
                ConfigWarning::PausedQueue { queue, .. } => Some(queue.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(paused, vec!["媒体::lane"], "{:?}", outcome.warnings);
    }

    #[test]
    fn an_auto_pool_on_a_wide_lane_never_warns() {
        // Concurrent copies are what a wider lane buys.
        let outcome = collect(&pool_on(" { parallelism 2 }", "auto"));
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(pool_nudges(&outcome), vec![], "{:?}", outcome.warnings);
    }

    #[test]
    fn the_run_path_does_not_carry_the_pool_nudge() {
        // Like `PausedQueue`, the nudge is for `afkd validate`, not every daemon load.
        let (_config, warnings) = load_with_warnings(&pool_on(" { parallelism 1 }", "auto"))
            .expect("a pool on a lane of one loads");
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::AutoInstancesOnQueue { .. })),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_grant_less_sandbox_emits_no_scratch_nudge_only_an_empty_error() {
        // A sandbox with no `read_only`/`read_write` grant confines no filesystem, so it
        // cannot sensibly name scratch: the empty `{ }` block is already a fatal
        // `EmptySandbox`, and a network-only sandbox binds no paths. Either way the
        // scratch nudge must stay silent — nudging a block with zero fs grants is noise.
        let empty = collect("sandbox a { }\nworkflow w { }\n");
        assert!(
            empty
                .errors
                .iter()
                .any(|e| matches!(e.error, ConfigError::EmptySandbox { .. })),
            "empty sandbox still faults: {:?}",
            empty.errors
        );
        assert!(
            !empty
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. })),
            "no scratch nudge on a grant-less sandbox: {:?}",
            empty.warnings
        );

        // A network-only sandbox is valid but binds no paths — still no nudge.
        let net_only = collect(
            "sandbox net { network none }\n\
             workflow w { in_sandbox net { run_cmd \"true\" } }\n",
        );
        assert!(net_only.errors.is_empty(), "{:?}", net_only.errors);
        assert!(
            !net_only
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. })),
            "no scratch nudge on a network-only sandbox: {:?}",
            net_only.warnings
        );
    }

    #[test]
    fn scratch_nudge_is_validate_surface_only_not_the_run_path() {
        // Mirrors the empty-workflow/matrix nudges: the migration steer rides the
        // `validate` (collecting) surface, so a plain run/reload's warning stream is
        // unchanged and a daemon load is not spammed. The first-`Err` `validate` path
        // (via `load_with_warnings`) never emits it.
        let (_cfg, warnings) = load_with_warnings(
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        )
        .unwrap();
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. })),
            "the run path carries no scratch nudge: {warnings:?}"
        );
    }

    #[test]
    fn collecting_a_clean_config_lowers_with_no_findings() {
        let outcome = collect("workflow w { run_cmd \"true\" }\n");
        assert!(outcome.errors.is_empty());
        assert!(outcome.warnings.is_empty());
        assert!(outcome.config.is_some());
    }

    // --- ADR-0064 (amended): the `@{run:…}` legality gate ------------------------

    /// Load pinned to an **empty** environment, so an `@{env:…}` reference cannot
    /// resolve against whatever the test host happens to export (this suite itself may
    /// run under afkd, which exports `AFKD_SCRATCH_DIR`).
    fn load_empty_env(src: &str) -> Result<Config, ConfigError> {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .env(std::collections::HashMap::new())
            .load()
    }

    #[test]
    fn an_unknown_run_ref_in_a_step_operand_faults_naming_the_legal_keys() {
        // A `@{run:scratch_dirr}` typo in a `run_cmd` faults `IllegalRunRef` naming
        // the late-bind set legal there (`scratch_dir`, `name`) and offering the
        // did-you-mean — never sliding through to `/bin/sh` as literal text.
        let err = load(
            "service s { trigger interval { every 1h } \
             run { run_cmd \"echo @{run:scratch_dirr}\" } }",
        )
        .unwrap_err();
        // The fix column names the legal set, led by the did-you-mean.
        assert!(err.fix_note().contains("scratch_dir"), "{}", err.fix_note());
        match err {
            ConfigError::IllegalRunRef {
                key,
                legal,
                suggestion,
                ..
            } => {
                assert_eq!(key, "scratch_dirr");
                assert_eq!(legal, vec!["scratch_dir".to_string(), "name".to_string()]);
                assert_eq!(suggestion.as_deref(), Some("scratch_dir"));
            }
            other => panic!("expected IllegalRunRef, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_set_position_faults_any_run_ref_none_legal() {
        // A `runs_dir "@{run:cost}"` — a position where NOTHING late-binds — faults
        // with the empty legal set (fix: "no `@{run:…}` reference is legal here").
        let err = load(
            "runs_dir \"@{run:cost}\"\n\
             service s { trigger interval { every 1h } run { run_cmd \"true\" } }",
        )
        .unwrap_err();
        match err {
            ConfigError::IllegalRunRef {
                key,
                legal,
                suggestion,
                ..
            } => {
                assert_eq!(key, "cost");
                assert!(legal.is_empty(), "no key is legal in a runs_dir value");
                assert_eq!(suggestion, None);
            }
            other => panic!("expected IllegalRunRef, got {other:?}"),
        }
    }

    #[test]
    fn a_key_legal_elsewhere_faults_naming_the_keys_legal_here() {
        // `@{run:cost}` is legal in a lifecycle comment, but a sandbox `read_write`
        // path is a late-bind position — so it faults there naming the late-bind set, not
        // the comment facts. The absolute-path shape rule does NOT also fire (the gate
        // owns run-ref legality), so this is the ONE fault.
        let outcome = collect(
            "sandbox b { network none; read_write \"@{run:cost}\" }\n\
             workflow w { in_sandbox b { run_cmd \"true\" } }\n",
        );
        let illegal: Vec<_> = outcome
            .errors
            .iter()
            .filter(|f| matches!(f.error, ConfigError::IllegalRunRef { .. }))
            .collect();
        assert_eq!(illegal.len(), 1, "exactly one fault: {:?}", outcome.errors);
        assert!(
            !outcome
                .errors
                .iter()
                .any(|f| matches!(f.error, ConfigError::RelativeSandboxPath { .. })),
            "the shape rule must not double-fault a run ref: {:?}",
            outcome.errors
        );
        match &illegal[0].error {
            ConfigError::IllegalRunRef { key, legal, .. } => {
                assert_eq!(key, "cost");
                assert_eq!(legal, &vec!["scratch_dir".to_string(), "name".to_string()]);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_legal_context_ref_validates_clean_at_every_late_bind_position() {
        // The two context keys are legal in a sandbox path, a
        // `work_dir`, an `env` value, and a step operand — a config using each loads clean.
        load(
            "sandbox b { network none; read_write \"@{run:scratch_dir}\" }\n\
             service s { sandbox b; work_dir \"@{run:name}/x\"; \
             env { NOTES \"@{run:scratch_dir}/notes.md\" } \
             trigger interval { every 1h } \
             run { create_dir \"@{run:scratch_dir}/@{run:name}\"; \
             run_cmd \"cat @{run:scratch_dir}/notes.md\" } }",
        )
        .expect("legal context refs load clean");
    }

    #[test]
    fn the_injected_env_vars_stayed_but_left_config_values() {
        // `@{env:AFKD_INSTANCE}` in a config VALUE is now a plain load fault (the
        // lazy env is reversed), while `$AFKD_INSTANCE` in a `run_cmd` BODY is left
        // verbatim for the shell — proof the env vars still exist, only the config-value
        // spelling changed.
        let err = load_empty_env(
            "service s { trigger interval { every 1h } \
             run { run_cmd \"echo @{env:AFKD_INSTANCE}\" } }",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::UndefinedEnv { ref name, .. } if name == "AFKD_INSTANCE"),
            "{err:?}"
        );
        // The `$`-body form is not afkd's to expand — it loads clean, carried verbatim.
        let cfg = load_empty_env(
            "service s { trigger interval { every 1h } \
             run { run_cmd \"worker --shard $AFKD_INSTANCE\" } }",
        )
        .expect("a $VAR body validates clean");
        let Step::RunCmd { cmd, .. } = &cfg.services[0].on_trigger[0] else {
            panic!("expected a run_cmd");
        };
        assert_eq!(cmd, "worker --shard $AFKD_INSTANCE");
    }

    #[test]
    fn env_scratch_dir_is_defined_once_and_re_exported() {
        // The env-var name lives in exactly one `pub const` (config's `env`), and
        // the engine re-exports that same definition — so the two can never disagree.
        assert_eq!(crate::env::ENV_SCRATCH_DIR, "AFKD_SCRATCH_DIR");
        assert_eq!(crate::ENV_SCRATCH_DIR, crate::env::ENV_SCRATCH_DIR);
    }

    #[test]
    fn warn_unnamed_scratch_counts_a_composite_scratch_path() {
        // A sandbox naming scratch only through a COMPOSITE `@{run:scratch_dir}/sub`
        // still counts as naming it (the substring predicate), so no nudge — while a
        // sandbox naming neither scratch nor a leaf still warns.
        let composite = collect(
            "sandbox s { network none; read_write \"@{run:scratch_dir}/sub\" }\n\
             workflow w { in_sandbox s { run_cmd \"true\" } }\n",
        );
        assert!(composite.errors.is_empty(), "{:?}", composite.errors);
        assert!(
            !composite
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. })),
            "a composite scratch path suppresses the nudge: {:?}",
            composite.warnings
        );
        // A `@{run:name}` grant is the leaf, not the dir — it does NOT count as naming
        // scratch, so that sandbox still warns.
        let leaf_only = collect(
            "sandbox s { network none; read_write \"@{run:name}\" }\n\
             workflow w { in_sandbox s { run_cmd \"true\" } }\n",
        );
        assert!(
            leaf_only
                .warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::SandboxOmitsScratch { .. })),
            "naming only the leaf still nudges: {:?}",
            leaf_only.warnings
        );
    }

    // --- ADR-0047 service `instances` property ----------------------------------

    /// The value bound to `name` in a service's `env` baseline, if any.
    fn env_of<'a>(svc: &'a Service, name: &str) -> Option<&'a str> {
        svc.env
            .iter()
            .find(|b| b.name == name)
            .map(|b| b.value.as_str())
    }

    #[test]
    fn instances_expands_to_n_suffixed_copies_with_identical_bodies() {
        // Decisions #1 (pure expansion) + #2 (naming, as amended by lang-v2 §12.5):
        // `instances 4` materializes exactly four services `bosse.0 … bosse.3` — copy 0
        // suffixed like the rest — and every body field is byte-identical across the
        // copies.
        let cfg = load(
            r#"
            service bosse {
              instances 4
              work_dir "/repo"
              autostart false
              trigger interval { every 1h }
              init { run_cmd "setup" }
              run { run_cmd "work" }
              cleanup { run_cmd "teardown" }
            }
            "#,
        )
        .unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["bosse.0", "bosse.1", "bosse.2", "bosse.3"]);
        // Bodies are byte-identical to the first copy (comparing everything but the
        // per-copy `name` and the injected `env` vars).
        let first = &cfg.services[0];
        for copy in &cfg.services[1..] {
            assert_eq!(copy.line, first.line);
            assert_eq!(copy.root, first.root);
            assert_eq!(copy.trigger, first.trigger);
            assert_eq!(copy.autostart, first.autostart);
            assert_eq!(copy.sandbox, first.sandbox);
            assert_eq!(copy.init, first.init);
            assert_eq!(copy.on_trigger, first.on_trigger);
            assert_eq!(copy.cleanup, first.cleanup);
        }
    }

    #[test]
    fn instances_one_and_absent_are_byte_for_byte_todays_service() {
        // Decision #3: `instances 1` and an absent key both yield a single service
        // named `bosse` (no suffix) with NO injected `AFKD_INSTANCE` var.
        for src in [
            r#"service bosse { instances 1; trigger interval { every 1h } run { run_cmd "x" } }"#,
            r#"service bosse { trigger interval { every 1h } run { run_cmd "x" } }"#,
        ] {
            let cfg = load(src).unwrap();
            assert_eq!(cfg.services.len(), 1, "for {src:?}");
            assert_eq!(cfg.services[0].name, "bosse", "for {src:?}");
            assert_eq!(
                env_of(&cfg.services[0], "AFKD_INSTANCE"),
                None,
                "for {src:?}"
            );
            assert_eq!(
                env_of(&cfg.services[0], "AFKD_INSTANCE_COUNT"),
                None,
                "for {src:?}"
            );
        }
    }

    #[test]
    fn each_instance_copy_gets_its_index_and_count_env_vars() {
        // Decision #5: every expanded copy's `env` carries `AFKD_INSTANCE` (0-based,
        // matching its suffix) and `AFKD_INSTANCE_COUNT` (the total N). The copy→spawn
        // hop is already covered by the service_env baseline test in the system crate,
        // since these are ordinary `service_env` bindings.
        let cfg = load(
            r#"service bosse { instances 3; trigger interval { every 1h } run { run_cmd "x" } }"#,
        )
        .unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["bosse.0", "bosse.1", "bosse.2"]);
        for svc in &cfg.services {
            // The injected index is the name's own suffix, read back through the one
            // parser rather than the position in the list.
            let (_, index) = crate::instance_split(&svc.name).expect("an expanded copy");
            assert_eq!(env_of(svc, "AFKD_INSTANCE"), Some(&*index.to_string()));
            assert_eq!(env_of(svc, "AFKD_INSTANCE_COUNT"), Some("3"));
        }
        // The point of going 0-based: the suffix and the injected index can no longer
        // disagree — copy `bosse.1` reads `AFKD_INSTANCE=1`, not `2`.
        assert_eq!(cfg.services[1].name, "bosse.1");
        assert_eq!(env_of(&cfg.services[1], "AFKD_INSTANCE"), Some("1"));
    }

    #[test]
    fn instances_ten_yields_ten_single_digit_names_over_one_base() {
        // At the `MAX_INSTANCES` cap every index is a single digit, so the copies sort
        // lexicographically in run order — `.1 .10 .2` never happens — with copy 0 first.
        let cfg = load(
            r#"service bosse { instances 10; trigger interval { every 1h } run { run_cmd "x" } }"#,
        )
        .unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "bosse.0", "bosse.1", "bosse.2", "bosse.3", "bosse.4", "bosse.5", "bosse.6",
                "bosse.7", "bosse.8", "bosse.9",
            ]
        );
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, names, "the copies must sort in run order");
    }

    #[test]
    fn expanded_instance_names_are_git_ref_safe() {
        // The invariant the naming rule buys: an expanded name reaches git as a branch
        // segment (`afkd/run/<segment>/<token>`, `afkd_system::worktree`) and the only
        // projection on the way is `name_segment`, which turns `::` into `.` and
        // lowercases. Every branch expansion can mint must pass `check-ref-format` —
        // asserted here as a pure predicate over its rules (the config crate is pure; the
        // real `git` oracle is `worktree.rs::an_instance_copys_name_cuts_a_real_branch`).
        // Scoped to expansion's own output: a hand-authored `service my service` is out of
        // scope by design.
        fn is_ref_format_legal(branch: &str) -> bool {
            let chars_ok = !branch.chars().any(|c| {
                c.is_whitespace()
                    || c.is_ascii_control()
                    || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
            });
            let components_ok = branch
                .split('/')
                .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"));
            chars_ok
                && components_ok
                && !branch.contains("..")
                && !branch.contains("@{")
                && !branch.ends_with('.')
                && !branch.ends_with('/')
        }
        // The predicate itself is not vacuous: each of `check-ref-format`'s refusals the
        // `.` separator could plausibly trip is caught.
        for bad in [
            "afkd/run/a..b/t",
            "afkd/run/.a/t",
            "afkd/run/db.lock/t",
            "afkd/run/a./",
            "afkd/run/a/t.",
            "afkd/run/a@{b/t",
            "afkd/run/a:b/t",
        ] {
            assert!(!is_ref_format_legal(bad), "{bad} should be refused");
        }
        for base in [
            "bosse",
            "ops::bosse",
            "Afkd::Develop",
            "a::b::c",
            "shard_worker2",
        ] {
            for n in 2..=super::MAX_INSTANCES {
                let src = format!(
                    r#"service {base} {{ instances {n}; trigger interval {{ every 1h }} run {{ run_cmd "x" }} }}"#
                );
                let cfg = load(&src).unwrap_or_else(|e| panic!("{base} × {n} should load: {e}"));
                assert_eq!(cfg.services.len(), n, "for {base} × {n}");
                for (i, svc) in cfg.services.iter().enumerate() {
                    assert_eq!(svc.name, instance_name(base, i), "for {base} × {n}");
                    // The full branch the worktree layer hands git, over the *encoded*
                    // segment.
                    let segment = crate::namespace::name_segment(&svc.name);
                    let branch = format!("afkd/run/{segment}/260814-073028-card-c1h2LTPp-1");
                    assert!(
                        is_ref_format_legal(&branch),
                        "`{branch}` is not a legal ref (from {})",
                        svc.name
                    );
                }
            }
        }
    }

    #[test]
    fn instances_out_of_range_is_a_config_error() {
        // Decision #6: `0` and `> super::MAX_INSTANCES` are hard `InvalidInstances` faults; the
        // boundary values `1` and `super::MAX_INSTANCES` load cleanly.
        for n in [0, super::MAX_INSTANCES + 1] {
            let src = format!(
                r#"service bosse {{ instances {n}; trigger interval {{ every 1h }} run {{ run_cmd "x" }} }}"#
            );
            match load(&src).unwrap_err() {
                ConfigError::InvalidInstances { value, .. } => assert_eq!(value, n.to_string()),
                other => panic!("expected InvalidInstances for {n}, got {other:?}"),
            }
        }
        for n in [1, super::MAX_INSTANCES] {
            let src = format!(
                r#"service bosse {{ instances {n}; trigger interval {{ every 1h }} run {{ run_cmd "x" }} }}"#
            );
            assert!(load(&src).is_ok(), "instances {n} should be accepted");
        }
    }

    #[test]
    fn queue_parallelism_out_of_range_is_rejected_at_the_declaration() {
        // The range half of the split (the grammar owns the shape): only a width past
        // the cap is a hard fault naming the lane — the cap's own neighbour and a width
        // well past it alike — while the boundaries `0` (a paused lane), `1` and the cap
        // itself load. The fault is sited at the
        // DECLARATION's line and file, not at the `parallelism` key: the block header is
        // what the operator edits. The fixture writes the bag two lines below the header
        // and pushes the lane past the first service, so neither address can pass by
        // accident.
        let src = |n: usize| {
            format!(
                "service bosse {{ trigger interval {{ every 1h }} run {{ run_cmd \"x\" }} }}\n\
                 queue 媒体-lane {{\n  parallelism {n}\n}}\n"
            )
        };
        for n in [super::MAX_QUEUE_PARALLELISM + 1, 99] {
            let outcome = collect(&src(n));
            let finding = outcome
                .errors
                .iter()
                .find(|f| matches!(f.error, ConfigError::InvalidQueueParallelism { .. }))
                .unwrap_or_else(|| panic!("no width fault for {n}: {:?}", outcome.errors));
            let ConfigError::InvalidQueueParallelism { name, value, line } = &finding.error else {
                unreachable!("matched above")
            };
            assert_eq!(
                (name.as_str(), value.as_str()),
                ("媒体-lane", &*n.to_string())
            );
            assert_eq!(*line, 2, "the fault cites the declaration, not the prop");
            assert_eq!(finding.file, PathBuf::from("afkd.conf"));
        }
        for n in [0, 1, super::MAX_QUEUE_PARALLELISM] {
            assert!(
                load(&src(n)).is_ok(),
                "parallelism {n} should be accepted at the boundary"
            );
        }
    }

    #[test]
    fn queue_parallelism_bounds_message_names_the_lane_and_its_fix() {
        // The wording the card renders, pinned (ADR-0074 prose convention), with the cap
        // interpolated from the constant rather than spelled twice. All three surfaces —
        // the `Display`, the card cell and the hint — name `0` as the **pause** rather
        // than as a fault, since it is the one width in range that does something
        // surprising. The specimen value is `33`, a width that really is out of range.
        let err = ConfigError::InvalidQueueParallelism {
            name: "媒体-lane".into(),
            value: "33".into(),
            line: 2,
        };
        assert_eq!(
            err.to_string(),
            format!(
                "invalid parallelism on queue `媒体-lane`: `33` must be a whole number from 0 \
                 to {}, where 0 pauses the lane (line 2)",
                super::MAX_QUEUE_PARALLELISM
            )
        );
        assert_eq!(
            err.card_message(),
            format!(
                "Queue `媒体-lane` parallelism `33` must be a whole number from 0 to {}, \
                 where 0 pauses the lane",
                super::MAX_QUEUE_PARALLELISM
            )
        );
        assert_eq!(
            err.fix_note(),
            format!(
                "Use a whole number of runs at once, 0–{} (0 pauses the lane)",
                super::MAX_QUEUE_PARALLELISM
            )
        );
    }

    #[test]
    fn instances_bounds_message_is_numeric_not_boolean() {
        // Drift-A guard: the bounds fault renders a numeric message, NOT the
        // boolean-hardcoded `InvalidServiceProp` one ("isn't a boolean").
        let err = load(
            r#"service bosse { instances 0; trigger interval { every 1h } run { run_cmd "x" } }"#,
        )
        .unwrap_err();
        let msg = err.card_message();
        assert!(msg.contains("whole number"), "message was: {msg}");
        assert!(!msg.contains("boolean"), "message was: {msg}");
    }

    #[test]
    fn instances_non_numeric_or_absent_value_is_a_config_error() {
        // A non-numeric operand and a bare `instances` with no value are each a hard
        // `InvalidInstances` fault (parse-shape reuses the same variant).
        for (src, value) in [
            (
                r#"service bosse { instances abc trigger interval { every 1h } run { run_cmd "x" } }"#,
                "abc",
            ),
            (
                "service bosse { instances\n trigger interval { every 1h } run { run_cmd \"x\" } }",
                "",
            ),
        ] {
            match load(src).unwrap_err() {
                ConfigError::InvalidInstances { value: got, .. } => {
                    assert_eq!(got, value, "for source {src:?}")
                }
                other => panic!("expected InvalidInstances for {src:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_body_fault_under_instances_is_reported_once_at_the_authored_block() {
        // Decision #7: validation runs pre-expansion, so a body fault on a service with
        // `instances 3` yields EXACTLY ONE finding (at the authored block), not three.
        // Driven through the collecting surface so every finding accumulates.
        let outcome = collect(
            "service bosse {\n\
             instances 3\n\
             trigger interval { every 1h }\n\
             env { 1bad \"v\" }\n\
             run { run_cmd \"x\" }\n\
             }\n",
        );
        let bad: Vec<_> = outcome
            .errors
            .iter()
            .filter(|f| matches!(f.error, ConfigError::BadEnvName { .. }))
            .collect();
        assert_eq!(bad.len(), 1, "{:?}", outcome.errors);
    }

    #[test]
    fn a_digit_suffixed_sibling_of_an_instances_base_is_reserved() {
        // The reservation rule: a service asking for >= 2 copies reserves every
        // `<base>.<index>` name a mint could produce in its namespace, across the whole definition
        // namespace. The fault is located at the offending definition — the one the
        // operator renames — and names the base's line, whichever comes first in the
        // file.
        let base =
            "service worker { instances 2; trigger interval { every 1h } run { run_cmd \"go\" } }";
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        for (name, sibling, base_first) in [
            // In range, out of range for this count (a later count bump must not collide
            // silently), the top of the cap, and the cross-kind case — a workflow shares
            // the namespace.
            ("worker.0", format!("service worker.0 {{ {quiet} }}"), true),
            ("worker.5", format!("service worker.5 {{ {quiet} }}"), true),
            ("worker.9", format!("service worker.9 {{ {quiet} }}"), true),
            (
                "worker.1",
                "workflow worker.1 { run_cmd \"go\" }".to_string(),
                true,
            ),
            // Declared *above* the base: the fault still lands on the sibling.
            ("worker.2", format!("service worker.2 {{ {quiet} }}"), false),
        ] {
            let src = if base_first {
                format!("{base}\n{sibling}\n")
            } else {
                format!("{sibling}\n{base}\n")
            };
            match load(&src).unwrap_err() {
                ConfigError::ReservedInstanceName {
                    name: got,
                    base: got_base,
                    base_line,
                    line,
                } => {
                    assert_eq!(got, name, "for {src:?}");
                    assert_eq!(got_base, "worker", "for {src:?}");
                    assert_eq!(base_line, if base_first { 1 } else { 2 }, "for {src:?}");
                    assert_eq!(line, if base_first { 2 } else { 1 }, "for {src:?}");
                }
                other => panic!("expected ReservedInstanceName for {src:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_reserved_name_is_scoped_to_its_own_namespace() {
        // ADR-0072: the reservation keys on `(namespace, bare)` like every other name
        // rule, so `ops::worker { instances 2 }` reserves `ops::worker.<index>` and a
        // global `worker.0` beside it is untouched.
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        let base = format!("service ops::worker {{ instances 2; {quiet} }}");
        assert!(
            load(&format!("{base}\nservice worker.0 {{ {quiet} }}\n")).is_ok(),
            "a global `worker.0` does not collide with `ops::worker`'s copies"
        );
        match load(&format!("{base}\nservice ops::worker.0 {{ {quiet} }}\n")).unwrap_err() {
            ConfigError::ReservedInstanceName { name, base, .. } => {
                assert_eq!(name, "ops::worker.0");
                assert_eq!(base, "ops::worker");
            }
            other => panic!("expected ReservedInstanceName, got {other:?}"),
        }
    }

    #[test]
    fn a_non_digit_suffix_and_a_lone_copy_name_both_load() {
        // The two negatives that bound the rule: `.x` is not an index suffix, and a lone
        // `worker.0` with no `worker` base beside it has no base to collide with. Plus
        // an underscore-suffixed sibling, an ordinary authored name: `report_2024` beside
        // `service report { instances 2 }` loads clean.
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        let two = "instances 2; trigger interval { every 1h } run { run_cmd \"go\" }";
        for src in [
            format!("service worker {{ {two} }}\nservice worker.x {{ {quiet} }}\n"),
            // A trailing `.`, a digit-led tail with a non-digit, and a non-ASCII digit
            // are all names expansion cannot mint.
            format!("service worker {{ {two} }}\nservice \"worker.\" {{ {quiet} }}\n"),
            format!("service worker {{ {two} }}\nservice worker.1x {{ {quiet} }}\n"),
            format!("service worker {{ {two} }}\nservice \"worker.١\" {{ {quiet} }}\n"),
            format!("service worker.0 {{ {quiet} }}\n"),
            format!("service report {{ {two} }}\nservice report_2024 {{ {quiet} }}\n"),
        ] {
            assert!(load(&src).is_ok(), "should load: {src:?}");
        }
    }

    #[test]
    fn only_mintable_copy_names_are_reserved() {
        // Lang-v2 §12.5 reserves `develop.0` to `develop.9` — exactly the names
        // `instance_name` can mint under `MAX_INSTANCES` — and nothing past them. The top
        // of the range is reserved even beside `instances 1`, while a two-digit index, a
        // padded index and v1's retired `+` suffix are ordinary names that load.
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        for sizing in ["instances 1; ", "instances 3; ", "instances auto; "] {
            let src =
                format!("service worker {{ {sizing}{quiet} }}\nservice worker.9 {{ {quiet} }}\n");
            match load(&src).unwrap_err() {
                ConfigError::ReservedInstanceName { name, base, .. } => {
                    assert_eq!((name.as_str(), base.as_str()), ("worker.9", "worker"));
                }
                other => panic!("expected ReservedInstanceName for {src:?}, got {other:?}"),
            }
            for ordinary in ["worker.10", "worker.01", "\"worker+1\""] {
                let src = format!(
                    "service worker {{ {sizing}{quiet} }}\nservice {ordinary} {{ {quiet} }}\n"
                );
                assert!(load(&src).is_ok(), "should load: {src:?}");
            }
        }
    }

    #[test]
    fn a_copy_name_beside_a_single_instance_service_is_reserved() {
        // ADR-0047 decision #8's precondition: the reservation no longer turns on the
        // count, because a lifecycle verb reads a family off the **live names** — a
        // hand-written `worker.0` beside `service worker { instances 1 }` would silently
        // join `worker`'s family. It used to load clean; now it is the same
        // `ReservedInstanceName` fault a count of 2 raises, naming both lines.
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        for base in ["instances 1; ", ""] {
            let src =
                format!("service worker {{ {base}{quiet} }}\nservice worker.0 {{ {quiet} }}\n");
            match load(&src).unwrap_err() {
                ConfigError::ReservedInstanceName {
                    name,
                    base,
                    base_line,
                    line,
                } => {
                    assert_eq!(name, "worker.0", "for {src:?}");
                    assert_eq!(base, "worker", "for {src:?}");
                    assert_eq!((base_line, line), (1, 2), "for {src:?}");
                }
                other => panic!("expected ReservedInstanceName for {src:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn instances_auto_yields_only_copy_zero() {
        // The `auto` amendment: the pool's copies are minted at run time, so load time
        // yields copy 0 alone — named `bosse.0` from the start (lang-v2 §12.5),
        // `AFKD_INSTANCE=0`, and stamped `pool` so
        // the app's controller can find it. `AFKD_INSTANCE_COUNT` is deliberately
        // absent: `hash % COUNT == INSTANCE` sharding cannot be sound over a pool whose
        // size changes under it.
        let cfg = load(
            r#"service bosse { instances auto; trigger interval { every 1h } run { run_cmd "x" } }"#,
        )
        .unwrap();
        assert_eq!(cfg.services.len(), 1);
        assert_eq!(cfg.services[0].name, "bosse.0");
        assert_eq!(cfg.services[0].pool, Some(PoolSpec::Auto));
        assert_eq!(env_of(&cfg.services[0], "AFKD_INSTANCE"), Some("0"));
        assert_eq!(env_of(&cfg.services[0], "AFKD_INSTANCE_COUNT"), None);
    }

    #[test]
    fn only_instances_auto_stamps_a_pool() {
        // `pool` is the single leak of `instances` past validation (decision #1 as
        // amended): a fixed count expands and leaves nothing behind, so every copy of
        // an `instances 3` — and a plain service — carries `None`.
        for src in [
            r#"service bosse { trigger interval { every 1h } run { run_cmd "x" } }"#,
            r#"service bosse { instances 1; trigger interval { every 1h } run { run_cmd "x" } }"#,
            r#"service bosse { instances 3; trigger interval { every 1h } run { run_cmd "x" } }"#,
        ] {
            let cfg = load(src).unwrap();
            for svc in &cfg.services {
                assert_eq!(svc.pool, None, "for {src:?}");
            }
        }
    }

    #[test]
    fn a_fixed_pools_names_are_the_shared_instance_name_rule() {
        // The `auto` pool's names are `instance_name`'s output by construction
        // (`autoscale` calls it), so proving the expansion equals it proves the
        // agreement.
        for base in ["bosse", "ops::bosse", "媒体_ingest"] {
            for n in 2..=super::MAX_INSTANCES {
                let src = format!(
                    r#"service "{base}" {{ instances {n}; trigger interval {{ every 1h }} run {{ run_cmd "x" }} }}"#
                );
                let cfg = load(&src).unwrap_or_else(|e| panic!("{base} × {n} should load: {e}"));
                let names: Vec<String> = cfg.services.iter().map(|s| s.name.clone()).collect();
                let minted: Vec<String> = (0..n).map(|k| instance_name(base, k)).collect();
                assert_eq!(names, minted, "for {base} × {n}");
                assert_eq!(
                    names[0],
                    format!("{base}.0"),
                    "copy 0 is suffixed like every other copy"
                );
            }
        }
    }

    #[test]
    fn instances_auto_takes_no_count() {
        // `instances` reads exactly one operand, so a trailing count is a hard fault —
        // the same `MissingSeparator` any two-operand property would earn. `instances
        // auto 5` (an authored ceiling) is explicitly not a v1 spelling, and it must not
        // silently load as plain `auto`.
        let src = r#"service bosse { instances auto 5
              trigger interval { every 1h } run { run_cmd "x" } }"#;
        let err = load(src).unwrap_err();
        assert!(
            matches!(err, ConfigError::MissingSeparator { .. }),
            "a trailing count must fault, not be swallowed: {err:?}"
        );
    }

    #[test]
    fn an_auto_base_reserves_its_pools_names() {
        // The reservation is inherited unchanged and covers `auto`, because the pool
        // mints `<base>.<index>` while the daemon runs, starting at `.0`.
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        let base = format!("service worker {{ instances auto; {quiet} }}");
        for name in ["worker.0", "worker.1", "worker.9"] {
            let src = format!(
                "{base}
service {name} {{ {quiet} }}
"
            );
            match load(&src).unwrap_err() {
                ConfigError::ReservedInstanceName {
                    name: got, base, ..
                } => {
                    assert_eq!(got, name, "for {src:?}");
                    assert_eq!(base, "worker", "for {src:?}");
                }
                other => panic!("expected ReservedInstanceName for {src:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_lifecycle_operand_reaches_the_base_but_never_a_copy() {
        // The one-scheme rule's consequence (documented on `Step::AfkdLifecycle`): copy 0
        // is `bosse.0`, not `bosse`, so `afkd_stop bosse` validates against the authored
        // name and reaches copy 0 through the family rule rather than by name. The
        // copies stay unaddressable from config — operands resolve against **authored**
        // names, before expansion — so `afkd_stop bosse.1` is the `UnknownService` hard
        // fault it always was.
        let quiet = "trigger interval { every 1h } run { run_cmd \"go\" }";
        for sizing in ["instances 3", "instances auto"] {
            let ok = format!(
                "service bosse {{ {sizing}; {quiet} }}
                 service ops {{ trigger interval {{ every 1h }} run {{ afkd_stop bosse }} }}
"
            );
            let cfg = load(&ok).unwrap_or_else(|e| panic!("`afkd_stop bosse` should load: {e}"));
            let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
            assert!(
                !names.contains(&"bosse"),
                "no copy keeps the bare name: {names:?}"
            );
            assert!(
                crate::instance_family("bosse", names.iter().copied())
                    .contains(&"bosse.0".to_string()),
                "the operand reaches copy 0 through the family: {names:?}"
            );
            let bad = format!(
                "service bosse {{ {sizing}; {quiet} }}
                 service ops {{ trigger interval {{ every 1h }} run {{ afkd_stop bosse.1 }} }}
"
            );
            match load(&bad).unwrap_err() {
                ConfigError::UnknownService { name, .. } => assert_eq!(name, "bosse.1"),
                other => panic!("expected UnknownService for {bad:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_hand_declared_name_colliding_with_an_expanded_copy_is_a_duplicate() {
        // #Collision (Drift B): two same-base `service bosse` blocks are caught
        // pre-expansion by the existing duplicate-name guard — no new collision code.
        let err = load(
            r#"
            service bosse { instances 2; trigger interval { every 1h } run { run_cmd "x" } }
            service bosse { trigger interval { every 1h } run { run_cmd "y" } }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::DuplicateDefinition { name, .. } => assert_eq!(name, "bosse"),
            other => panic!("expected DuplicateDefinition, got {other:?}"),
        }
    }

    // --- the `plugin NAME { … }` block (ADR-0082 §1) ---------------------------

    /// Two `plugin` blocks configuring the same installed plugin are a
    /// `DuplicateDefinition` naming **both** lines — within one file and across an
    /// `include` alike, located at the repeat's file, exactly as a `map` duplicate is.
    #[test]
    fn two_plugin_blocks_for_one_plugin_are_a_duplicate_definition() {
        let err =
            load("plugin webui {\n  port 8770\n}\nplugin webui {\n  port 8771\n}").unwrap_err();
        match err {
            ConfigError::DuplicateDefinition {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!(name, "webui");
                // Byte-exact keying, so the fault always carries one spelling and the
                // `also spelled` tail never renders for a plugin.
                assert_eq!(first_name, "webui");
                assert_eq!((first_line, second_line), (1, 4));
            }
            other => panic!("expected DuplicateDefinition, got {other:?}"),
        }

        // Across an `include`, located at the repeat's file — the one the operator edits.
        let loader = MemoryLoader::new()
            .with(
                "afkd.conf",
                "plugin webui {\n  port 8770\n}\ninclude \"more.conf\"\n",
            )
            .with("more.conf", "plugin webui {\n  port 8771\n}\n");
        let outcome = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load_collecting();
        let finding = outcome
            .errors
            .iter()
            .find(|f| matches!(f.error, ConfigError::DuplicateDefinition { .. }))
            .unwrap_or_else(|| panic!("no duplicate: {:?}", outcome.errors));
        assert_eq!(finding.file, std::path::Path::new("more.conf"));

        // A scoped name duplicates on its own bytes too, so scoped names need no check
        // of their own.
        let err = load("plugin @testplugs/webui { }\nplugin @testplugs/webui { }").unwrap_err();
        assert!(
            matches!(&err, ConfigError::DuplicateDefinition { name, .. }
                if name == "@testplugs/webui"),
            "{err:?}"
        );
    }

    /// A plugin name lives in its **own** namespace: it names an installed directory, not
    /// a config definition, so `service webui` beside `plugin webui` is not a collision.
    ///
    /// The standing proof of that decision — it reds the moment plugin names are folded
    /// into `check_unique_names`'s flat definition namespace.
    #[test]
    fn a_plugin_may_share_a_name_with_a_service() {
        let cfg = load(
            "plugin webui {\n  port 8770\n}\n\
             service webui { trigger interval { every 1h } run { run_cmd \"true\" } }\n",
        )
        .expect("a plugin name never collides with a definition name");
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].name, "webui");
        assert_eq!(cfg.services[0].name, "webui");

        // The control: the *definition* namespace still collides with itself, so the test
        // above is about the plugin pass being separate, not about the check being gone.
        let err = load("workflow webui { run_cmd \"true\" }\nqueue webui\n").unwrap_err();
        assert!(
            matches!(err, ConfigError::DuplicateDefinition { .. }),
            "{err:?}"
        );
    }

    /// A plugin name is a **directory** name, so — alone among every name in this DSL —
    /// it is compared byte-exact rather than case-folded: `plugin WebUI` and
    /// `plugin webui` are two different plugins.
    #[test]
    fn two_plugin_blocks_differing_in_case_are_two_plugins() {
        let cfg = load("plugin WebUI {\n  port 8770\n}\nplugin webui {\n  port 8771\n}")
            .expect("two spellings are two plugins");
        assert_eq!(cfg.plugins.len(), 2);
        assert_eq!(cfg.plugins[0].name, "WebUI");
        assert_eq!(cfg.plugins[1].name, "webui");

        // The control, in the same shape: a `map` name *does* fold, so the byte-exact
        // rule above is this pass's own and not something the whole loader lost.
        let err = load("map Repos {\n  blog x\n}\nmap repos {\n  api y\n}").unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateMap { .. }), "{err:?}");
    }

    // --- map directives (ADR-0061 §10) -----------------------------------------

    /// Two top-level `map` directives binding the same name are a `DuplicateMap`
    /// fault — reported against the second, with the first + second lines — both
    /// within one file and across an `include` (the post-merge, cross-file check).
    #[test]
    fn duplicate_map_name_faults() {
        let err = load("map repos {\n  blog x\n}\nmap repos {\n  api y\n}").unwrap_err();
        match err {
            ConfigError::DuplicateMap {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!(name, "repos");
                assert_eq!(first_name, "repos");
                assert_eq!(first_line, 1);
                assert_eq!(second_line, 4);
            }
            other => panic!("expected DuplicateMap, got {other:?}"),
        }

        // The duplicate spans files: one in the root, one in an included file. Map
        // names are their own namespace, so the collision is map-vs-map only.
        let loader = MemoryLoader::new()
            .with(
                "afkd.conf",
                "map repos {\n  blog x\n}\ninclude \"more.conf\"\n",
            )
            .with("more.conf", "map repos {\n  api y\n}\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateMap { name, .. } if name == "repos"));
    }

    /// ADR-0072 §3: `map` duplicate detection keys on the qualified pair
    /// `(namespace, bare)`, mirroring `check_unique_names`. Two `foo::m` collide;
    /// `foo::m` and a bare `m` are distinct maps.
    #[test]
    fn duplicate_map_name_keys_on_the_qualified_pair() {
        // Two `foo::m` share `(foo, m)` — a `DuplicateMap`, reported on the full literal.
        let err = load("map foo::m {\n  a x\n}\nmap foo::m {\n  b y\n}").unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateMap { name, .. } if name == "foo::m"));

        // `foo::m` (`(foo, m)`) and a bare `m` (`("", m)`) are distinct keys — clean.
        // (A stray map is collected, well-formedness-checked, then dropped.)
        load("map foo::m {\n  a x\n}\nmap m {\n  b y\n}").unwrap();
    }

    /// A well-formed `map` beside a real service loads `Ok`: the map is collected,
    /// well-formedness-checked, and then dropped (never lowered) — the `Config`
    /// carries the service with no map residue and no spurious fault. It also shares
    /// its name with a service freely, since map names are their own namespace.
    #[test]
    fn a_valid_map_loads_and_produces_nothing() {
        let cfg = load(
            "map repos {\n  \
               blog \"@{env:AFKD_HOOK_BLOG}\"\n  \
               api  \"@{env:AFKD_HOOK_API}\"\n\
             }\n\
             service repos {\n  \
               trigger interval { every 1h }\n  \
               run { run_cmd \"true\" }\n\
             }\n",
        )
        .unwrap();
        assert_eq!(cfg.services.len(), 1);
        assert_eq!(cfg.services[0].name, "repos");
    }

    /// A `map` named `env` is legal and loads `✓`, but warns — the one warning
    /// ADR-0061 defines (§5): it shadows the `@{env:…}` namespace. Located at the
    /// `map` block line, and no fault.
    #[test]
    fn a_map_named_env_warns() {
        let (cfg, warnings) = load_with_warnings(
            "map env {\n  AFKD_X secret\n}\n\
             service s { trigger interval { every 1h }\nrun { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(cfg.services.len(), 1);
        let w = warnings
            .iter()
            .find(|w| matches!(w, ConfigWarning::MapNamedReserved { .. }))
            .unwrap_or_else(|| panic!("expected a MapNamedReserved warning in {warnings:?}"));
        match w {
            ConfigWarning::MapNamedReserved {
                namespace, line, ..
            } => {
                assert_eq!(*namespace, ReservedNamespace::Env);
                assert_eq!(*line, 1);
            }
            other => panic!("expected MapNamedReserved, got {other:?}"),
        }
    }

    /// A `map` named `run` is the same rule (ADR-0064): legal, loads `✓`, but warns
    /// that it shadows the `@{run:…}` run-facts namespace, at the `map` block line.
    #[test]
    fn a_map_named_run_warns() {
        let (cfg, warnings) = load_with_warnings(
            "map run {\n  duration forever\n}\n\
             service s { trigger interval { every 1h }\nrun { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(cfg.services.len(), 1);
        let w = warnings
            .iter()
            .find(|w| matches!(w, ConfigWarning::MapNamedReserved { .. }))
            .unwrap_or_else(|| panic!("expected a MapNamedReserved warning in {warnings:?}"));
        match w {
            ConfigWarning::MapNamedReserved {
                namespace, line, ..
            } => {
                assert_eq!(*namespace, ReservedNamespace::Run);
                assert_eq!(*line, 1);
            }
            other => panic!("expected MapNamedReserved, got {other:?}"),
        }
    }

    // --- names fold case --------------------------------------

    /// Two definitions whose `(namespace, bare)` folds equal are one name, so declaring
    /// both fails to load — across kinds, across `include`s, and at any depth. The fault
    /// names **both** spellings and both lines rather than claiming a name was written
    /// twice.
    #[test]
    fn two_definitions_differing_only_in_case_are_one_name() {
        // Across kinds, in one file: a `workflow` and a `queue` are one namespace.
        let err = load("workflow Heavy {\n  run_cmd \"true\"\n}\nqueue heavy\n").unwrap_err();
        match err {
            ConfigError::DuplicateDefinition {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!((first_name.as_str(), name.as_str()), ("Heavy", "heavy"));
                assert_eq!((first_line, second_line), (1, 4));
            }
            other => panic!("expected DuplicateDefinition, got {other:?}"),
        }

        // A non-ASCII pair, which an ASCII-only fold would let through as two services.
        let err = load(
            "service MÜNCHEN::部署 { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             service münchen::部署 { trigger interval { every 1h } run { run_cmd \"true\" } }\n",
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::DuplicateDefinition { name, first_name, .. }
                if first_name == "MÜNCHEN::部署" && name == "münchen::部署"),
            "got {err:?}"
        );

        // Across an `include`, at depth 3 — the split-file half-rename this guards.
        let loader = MemoryLoader::new()
            .with(
                "afkd.conf",
                "agent a::b::Coder { worker claude { } }\ninclude \"more.conf\"\n",
            )
            .with("more.conf", "agent a::b::coder { worker claude { } }\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap_err();
        assert!(
            matches!(&err, ConfigError::DuplicateDefinition { name, first_name, first_line, second_line }
                if first_name == "a::b::Coder" && name == "a::b::coder"
                    && (*first_line, *second_line) == (1, 1)),
            "got {err:?}"
        );

        // …and the pair that collides on the bare name *and* the namespace spelling is
        // one fault, not two: `check_namespace_case` yields to this pass.
        let outcome = collect(
            "service Afkd::x { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             service afkd::x { trigger interval { every 1h } run { run_cmd \"true\" } }\n",
        );
        assert_eq!(
            outcome.errors.len(),
            1,
            "one typo, one fault: {:?}",
            outcome.errors
        );
        assert!(has_error(&outcome, |e| matches!(
            e,
            ConfigError::DuplicateDefinition { .. }
        )));
    }

    /// A `map` name is a name too, and so is a reserved instance base: both fold.
    #[test]
    fn maps_and_reserved_instance_bases_fold_case() {
        let err = load("map Repos {\n  blog x\n}\nmap repos {\n  api y\n}").unwrap_err();
        match err {
            ConfigError::DuplicateMap {
                name,
                first_name,
                first_line,
                second_line,
            } => {
                assert_eq!((first_name.as_str(), name.as_str()), ("Repos", "repos"));
                assert_eq!((first_line, second_line), (1, 4));
            }
            other => panic!("expected DuplicateMap, got {other:?}"),
        }

        // `service worker` reserves `Worker.1` for its copies, whatever the case — and
        // the fault names the base as the `service` block spelled it, so the operator
        // can find it.
        let err = load(
            "service worker { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             workflow Worker.1 {\n  run_cmd \"true\"\n}\n",
        )
        .unwrap_err();
        match err {
            ConfigError::ReservedInstanceName {
                name,
                base,
                base_line,
                line,
            } => {
                assert_eq!((name.as_str(), base.as_str()), ("Worker.1", "worker"));
                assert_eq!((base_line, line), (1, 2));
            }
            other => panic!("expected ReservedInstanceName, got {other:?}"),
        }
    }

    /// Namespaces are implicit, so two definitions spelling one differently would
    /// otherwise merge under the fold while the dashboard drew two groups. That is a
    /// hard load error, at any depth, naming both spellings and both lines.
    #[test]
    fn one_namespace_spelled_two_ways_fails_to_load() {
        // Depth 1: two different definitions, one namespace, two spellings.
        let outcome = collect(
            "service Afkd::a { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             service afkd::b { trigger interval { every 1h } run { run_cmd \"true\" } }\n",
        );
        assert!(outcome.config.is_none());
        match outcome.errors.as_slice() {
            [finding] => match &finding.error {
                ConfigError::NamespaceCaseConflict {
                    namespace,
                    first,
                    first_line,
                    line,
                } => {
                    assert_eq!((first.as_str(), namespace.as_str()), ("Afkd", "afkd"));
                    assert_eq!((*first_line, *line), (1, 2));
                }
                other => panic!("expected NamespaceCaseConflict, got {other:?}"),
            },
            other => panic!("expected exactly one finding, got {other:?}"),
        }

        // Depth 3, blaming the **middle** rung and only it: the outer `a` agrees, so it
        // is not named, and the deeper `a::B::c`/`a::b::c` disagreement is downstream of
        // this one rather than a second fault.
        let outcome = collect(
            r#"
            service a::B::c::x { trigger none run { run_cmd "true" } }
            service a::b::c::y { trigger none run { run_cmd "true" } }
            "#,
        );
        match outcome.errors.as_slice() {
            [finding] => assert!(
                matches!(&finding.error, ConfigError::NamespaceCaseConflict { namespace, first, first_line, line }
                    if first == "a::B" && namespace == "a::b" && (*first_line, *line) == (2, 3)),
                "got {:?}",
                finding.error
            ),
            other => panic!("expected exactly one finding, got {other:?}"),
        }

        // The decision-10 suppression is a yield, not a swallow: the fold-duplicate pair
        // raises its `DuplicateDefinition` and a *third* definition under the second
        // spelling still raises the namespace fault against the first.
        let outcome = collect(
            "service Afkd::x { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             service afkd::x { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             service afkd::y { trigger interval { every 1h } run { run_cmd \"true\" } }\n",
        );
        assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
        assert!(has_error(&outcome, |e| matches!(
            e,
            ConfigError::DuplicateDefinition { .. }
        )));
        assert!(
            has_error(&outcome, |e| matches!(e,
                ConfigError::NamespaceCaseConflict { namespace, first, .. }
                    if first == "Afkd" && namespace == "afkd")),
            "{:?}",
            outcome.errors
        );

        // A namespace spelled one way throughout is clean at any depth, however many
        // definitions and kinds share it.
        load(
            "agent a::B::c::x { worker claude { } }\n\
             service a::B::c::y { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             queue a::B::heavy\n",
        )
        .unwrap();
    }

    /// A reference resolves across case **and is stamped** with the declared spelling —
    /// which is what lets the engine keep its byte-exact `find`. All six reference
    /// surfaces, each declared PascalCase and referenced lowercase.
    #[test]
    fn a_reference_resolves_across_case_and_is_stamped_as_declared() {
        let cfg = load(
            r#"
            agent Afkd::Coder { worker claude { } }
            workflow Afkd::Build { run_cmd "true" }
            sandbox Afkd::RepoOnly { network none }
            queue Afkd::Heavy
            service Afkd::Develop {
              sandbox afkd::repoonly
              queue afkd::heavy { priority high }
              trigger interval { every 1h }
              run {
                run_agent afkd::coder
                run_workflow afkd::build
                in_sandbox afkd::repoonly { run_cmd "true" }
                afkd_queue afkd::heavy { parallelism 2 }
              }
            }
            "#,
        )
        .unwrap();
        let svc = &cfg.services[0];
        // The authored spelling is what the wire, the dashboard and the CLI keep showing.
        assert_eq!(svc.name, "Afkd::Develop");
        // The two service properties carry the **declared** literals.
        assert_eq!(svc.sandbox.as_deref(), Some("Afkd::RepoOnly"));
        assert_eq!(
            svc.queue,
            Some(QueueRef {
                name: "Afkd::Heavy".into(),
                priority: QueuePriority::High,
            })
        );
        // …and so does every step that names a definition.
        let named: Vec<String> = svc
            .on_trigger
            .iter()
            .map(|step| match step {
                Step::RunAgent { name, .. } => format!("run_agent {name}"),
                Step::RunWorkflow { name, .. } => format!("run_workflow {name}"),
                Step::InSandbox { name, .. } => format!("in_sandbox {name}"),
                Step::AfkdQueue { queue, .. } => format!("afkd_queue {queue}"),
                other => panic!("unexpected step {other:?}"),
            })
            .collect();
        assert_eq!(
            named,
            [
                "run_agent Afkd::Coder",
                "run_workflow Afkd::Build",
                "in_sandbox Afkd::RepoOnly",
                "afkd_queue Afkd::Heavy",
            ]
        );
    }

    /// A lifecycle verb resolves across case too — and a differently-cased own name is
    /// still `self`, so §8's vacuous-wait rejection still bites it.
    #[test]
    fn a_lifecycle_target_resolves_and_owns_itself_across_case() {
        // `afkd_stop <other>` in the other spelling resolves at load.
        load(
            r#"
            service afkd::develop { trigger none run { run_cmd "true" } }
            service afkd::watcher {
              trigger none
              run { afkd_stop Afkd::Develop }
            }
            "#,
        )
        .unwrap();

        // …and a differently-cased *own* name is still `self`, so the wait is vacuous.
        let err = load(
            r#"
            service afkd::develop {
              trigger none
              init { afkd_stop AFKD::DEVELOP { wait true } }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::SelfWaitNotAllowed { step, .. } => assert_eq!(step, "afkd_stop"),
            other => panic!("expected a self-wait fault, got {other:?}"),
        }
    }

    /// The did-you-mean for an unknown namespace survives the fold: the blamed path is
    /// scored folded (so a cased near-miss still earns a hint at all) and the hint is
    /// offered in the **declared** spelling.
    #[test]
    fn an_unknown_namespace_hint_is_offered_as_declared() {
        let err = load(
            "agent Afkd::Coder { worker claude { } }\n\
             service s {\n  \
               trigger interval { every 1h }\n  \
               run { run_agent afkdd::coder }\n\
             }\n",
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                namespace,
                suggestion,
                ..
            } => {
                assert_eq!(namespace, "afkdd");
                assert_eq!(suggestion.as_deref(), Some("Afkd"));
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
    }

    /// A map's *name* folds, so a `map ENV` shadows `@{env:…}` exactly as `map env`
    /// does — and the warning that says so has to fold with it, or it would go silent on
    /// the very spelling the fold newly lets shadow (the same for `map RUN`).
    #[test]
    fn a_reserved_map_name_warns_in_any_case() {
        for (src, expected) in [
            ("map ENV {\n  AFKD_X secret\n}\n", ReservedNamespace::Env),
            ("map Run {\n  duration forever\n}\n", ReservedNamespace::Run),
        ] {
            let (_, warnings) = load_with_warnings(&format!(
                "{src}service s {{ trigger interval {{ every 1h }}\nrun {{ run_cmd \"true\" }} }}"
            ))
            .unwrap();
            let found = warnings.iter().find_map(|w| match w {
                ConfigWarning::MapNamedReserved {
                    namespace, line, ..
                } => Some((*namespace, *line)),
                _ => None,
            });
            assert_eq!(found, Some((expected, 1)), "for `{src}`: {warnings:?}");
        }
    }

    /// The things that must **not** fold: an `env { }` block's variable names are POSIX
    /// environment names, so `PATH` and `path` are two bindings, not a `DuplicateEnvKey`.
    #[test]
    fn environment_variable_names_do_not_fold() {
        let cfg = load(
            "service s {\n  \
               env { PATH \"/upper\"; path \"/lower\" }\n  \
               trigger interval { every 1h }\n  \
               run { run_cmd \"true\" }\n\
             }\n",
        )
        .unwrap();
        let bindings: Vec<(&str, &str)> = cfg.services[0]
            .env
            .iter()
            .map(|b| (b.name.as_str(), b.value.as_str()))
            .collect();
        assert_eq!(bindings, [("PATH", "/upper"), ("path", "/lower")]);
    }

    // --- keys { } keymap lowering (keybindings slice 1) ----------------------

    /// The lowered chords bound to `action` in `scope`, from a `keys`-only config.
    fn keymap_of(src: &str) -> Keymap {
        load(src)
            .unwrap_or_else(|e| panic!("`{src}` should validate: {e:?}"))
            .keymap
    }

    #[test]
    fn no_keys_block_lowers_to_the_default_keymap() {
        // AC: a config with no `keys {}` block lowers to the exact stock default — even
        // a real service-bearing config leaves the keymap untouched.
        let cfg =
            load("service s { trigger interval { every 1h }\nrun { run_cmd \"true\" } }").unwrap();
        assert_eq!(cfg.keymap, Keymap::default());
        // A wholly empty config is the default too.
        assert_eq!(load("").unwrap().keymap, Keymap::default());
    }

    #[test]
    fn a_rebind_changes_the_map_and_leaves_other_actions_default() {
        // AC: a rebind changes the lowered keymap; an absent action keeps its default.
        let keymap = keymap_of("keys { overview { service_stop w } }");
        assert_eq!(
            keymap.chords(Scope::Overview, "service_stop"),
            &[chord("w")]
        );
        // An untouched action keeps its stock binding.
        assert_eq!(
            keymap.chords(Scope::Overview, "service_start"),
            &[chord("s")]
        );
        // …and every other scope is untouched too.
        assert_eq!(
            keymap.chords(Scope::Global, "quit"),
            &[chord("q"), chord("ctrl-c")]
        );
    }

    #[test]
    fn two_blocks_binding_one_action_last_wins_without_a_steal() {
        // AC: two blocks binding the same action → last wins, and rebinding the SAME
        // action steals nothing (no warning).
        let (cfg, warnings) = load_with_warnings(
            "keys { overview { service_stop x } }\nkeys { overview { service_stop y } }",
        )
        .unwrap();
        assert_eq!(
            cfg.keymap.chords(Scope::Overview, "service_stop"),
            &[chord("y")]
        );
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::KeySteal { .. })),
            "a same-action rebind must not steal: {warnings:?}"
        );
    }

    #[test]
    fn within_block_key_collision_is_a_hard_error() {
        // AC: a within-scope duplicate key in one block fails validate, naming both
        // actions. Covers a plain char, a chord, and the two decision-#1 boundaries.
        let err = load("keys { overview { service_start z; service_stop z } }").unwrap_err();
        match err {
            ConfigError::KeyCollision {
                key,
                first,
                second,
                scope,
                ..
            } => {
                assert_eq!(key, "z");
                assert_eq!(first, "service_start");
                assert_eq!(second, "service_stop");
                assert_eq!(scope, "overview");
            }
            other => panic!("expected KeyCollision, got {other:?}"),
        }
        // A ctrl-chord collides the same way.
        assert!(matches!(
            load("keys { overview { service_start ctrl-x; service_stop ctrl-x } }").unwrap_err(),
            ConfigError::KeyCollision { .. }
        ));
        // Decision #1: `output.tree.up` and `output.log.up` sharing a key in ONE block
        // does NOT collide (the panes never share a dispatch context).
        keymap_of("keys { output { tree { up w }\nlog { up w } } }");
        // …but an output-FRAME key colliding with a tree key DOES (the frame folds into
        // both sub-panes).
        assert!(matches!(
            load("keys { output { back w\ntree { up w } } }").unwrap_err(),
            ConfigError::KeyCollision { .. }
        ));
    }

    #[test]
    fn the_queues_scope_shadows_the_overview_fold_without_colliding_or_stealing() {
        // `queues` is its own scope with its own dispatch context, so the stock
        // `queues.narrow`/`widen` (`h`/`l`) coexist with `overview.group_collapse`/
        // `group_expand` on the same chords — no collision (that is per-context) and no steal
        // (likewise). A within-block duplicate inside `queues { … }` is still a hard error, so
        // the new scope loses none of the validation the others get.
        let keymap = Keymap::default();
        assert_eq!(
            keymap.chords(Scope::Queues, "narrow"),
            &[chord("h"), named(NamedKey::Left)]
        );
        assert_eq!(
            keymap.chords(Scope::Queues, "widen"),
            &[chord("l"), named(NamedKey::Right)]
        );
        assert_eq!(
            keymap.chords(Scope::Overview, "group_collapse"),
            &[chord("h"), named(NamedKey::Left)],
            "the overview keeps the same chords, in its own context"
        );

        // Binding `h` under `queues` raises neither an error nor a steal against
        // `overview.group_collapse` — the two are live at one instant but resolved by
        // precedence, not by union.
        let (cfg, warnings) = load_with_warnings("keys { queues { narrow h } }").unwrap();
        assert_eq!(cfg.keymap.chords(Scope::Queues, "narrow"), &[chord("h")]);
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w, ConfigWarning::KeySteal { .. })),
            "a `queues` binding steals nothing from `overview`: {warnings:?}"
        );

        // A rebind moves both verbs and leaves the rest of the map alone.
        let keymap = keymap_of("keys { queues { narrow \",\" ; widen \".\" } }");
        assert_eq!(keymap.chords(Scope::Queues, "narrow"), &[chord(",")]);
        assert_eq!(keymap.chords(Scope::Queues, "widen"), &[chord(".")]);
        assert_eq!(
            keymap.chords(Scope::Overview, "group_collapse"),
            &[chord("h"), named(NamedKey::Left)]
        );
        // An action with no value unbinds it, leaving its twin bound.
        let keymap = keymap_of("keys { queues { narrow } }");
        assert!(keymap.chords(Scope::Queues, "narrow").is_empty());
        assert_eq!(
            keymap.chords(Scope::Queues, "widen"),
            &[chord("l"), named(NamedKey::Right)]
        );

        // …and a duplicate *within* `queues` is the same hard error every other scope raises.
        match load("keys { queues { narrow z; widen z } }").unwrap_err() {
            ConfigError::KeyCollision {
                key,
                first,
                second,
                scope,
                ..
            } => {
                assert_eq!((key.as_str(), first.as_str()), ("z", "narrow"));
                assert_eq!((second.as_str(), scope.as_str()), ("widen", "queues"));
            }
            other => panic!("expected KeyCollision, got {other:?}"),
        }
        // An action `queues` does not have is still refused, so the scope is a closed set.
        match load("keys { queues { service_start s } }").unwrap_err() {
            ConfigError::KeyUnknownAction { scope, action, .. } => {
                assert_eq!(
                    (scope.as_str(), action.as_str()),
                    ("queues", "service_start")
                );
            }
            other => panic!("expected KeyUnknownAction, got {other:?}"),
        }
        // `queues` is a top-level block, not a sub-block of `overview`.
        assert!(matches!(
            load("keys { overview { queues { narrow z } } }").unwrap_err(),
            ConfigError::KeyUnknownAction { .. } | ConfigError::KeyUnknownScope { .. }
        ));
    }

    #[test]
    fn unknown_scope_action_token_and_sequence_are_hard_errors() {
        // AC: unknown action, unknown key token, and a space-atom sequence each fail
        // validate with a specific message; plus decision #2's unknown scope.
        match load("keys { overview { service_strt s } }").unwrap_err() {
            ConfigError::KeyUnknownAction { scope, action, .. } => {
                assert_eq!(scope, "overview");
                assert_eq!(action, "service_strt");
            }
            other => panic!("expected KeyUnknownAction, got {other:?}"),
        }
        match load("keys { overview { service_stop £ } }").unwrap_err() {
            ConfigError::KeyUnknownToken { token, .. } => assert_eq!(token, "£"),
            other => panic!("expected KeyUnknownToken, got {other:?}"),
        }
        // A `ctrl-<not-a-key>` is an unknown token too.
        assert!(matches!(
            load("keys { overview { service_stop ctrl-nope } }").unwrap_err(),
            ConfigError::KeyUnknownToken { .. }
        ));
        match load("keys { overview { first \"g g\" } }").unwrap_err() {
            ConfigError::KeySequenceUnsupported { atom, .. } => assert_eq!(atom, "g g"),
            other => panic!("expected KeySequenceUnsupported, got {other:?}"),
        }
        match load("keys { bogus { quit q } }").unwrap_err() {
            ConfigError::KeyUnknownScope { scope, .. } => assert_eq!(scope, "bogus"),
            other => panic!("expected KeyUnknownScope, got {other:?}"),
        }
    }

    #[test]
    fn a_ctrl_chord_with_a_capital_letter_is_a_hard_error_naming_the_lowercase_spelling() {
        // AC: `quit ctrl-Q` fails to load at its own line, and the fix note hands the
        // author `ctrl-q`. Without this the binding loaded clean and — merge being
        // last-writer-wins over the whole chord list — took the stock `q ctrl-c` with
        // it, leaving a dashboard that advertises `Ctrl+Q` and cannot be quit at all.
        let src = "# a keys-only config\nkeys {\n  global {\n    quit ctrl-Q\n  }\n}\n";
        match load(src).unwrap_err() {
            ConfigError::KeyCtrlUppercase { ref chord, line } => {
                assert_eq!(chord, "ctrl-Q");
                assert_eq!(line, 4);
            }
            other => panic!("expected KeyCtrlUppercase, got {other:?}"),
        }
        assert_eq!(
            load(src).unwrap_err().fix_note(),
            "Write `ctrl-q` — the terminal cannot distinguish Ctrl+Shift"
        );

        // The lowercase spelling the fix names does load, in that same place.
        assert_eq!(
            keymap_of("keys { global { quit ctrl-q } }").chords(Scope::Global, "quit"),
            &[chord("ctrl-q")]
        );

        // Neighbouring ctrl chords are untouched: a case-less key parses, and a
        // `ctrl-<not-a-key>` still reports as the unknown token it always was.
        keymap_of("keys { overview { service_stop ctrl-1\nservice_run \"ctrl-?\" } }");
        assert!(matches!(
            load("keys { overview { service_stop ctrl-N } }").unwrap_err(),
            ConfigError::KeyCtrlUppercase { .. }
        ));
        assert!(matches!(
            load("keys { overview { service_stop ctrl-Enter } }").unwrap_err(),
            ConfigError::KeyUnknownToken { .. }
        ));

        // A bare uppercase char is a different physical key, not a modifier spelling:
        // it stays legal and keeps dispatching — including the two stock ones the
        // rule must not catch.
        assert_eq!(
            keymap_of("keys { global { quit Q } }").action_for(Scope::Global, chord("Q")),
            Some("quit")
        );
        let stock = Keymap::default();
        assert_eq!(
            stock.action_for(Scope::Overview, chord("H")),
            Some("group_collapse_all")
        );
        assert_eq!(
            stock.action_for(Scope::OutputTree, chord("G")),
            Some("follow_frontier")
        );
    }

    #[test]
    fn the_retired_zoom_action_fails_to_load_naming_itself() {
        // ADR-0076, under ADR-0069's no-backward-compat rule: the run view's `zoom`
        // action is **removed**, not aliased and not silently ignored — so a config that still
        // binds it under `output` fails to load with the existing unknown-action error, naming
        // the retired action so the operator can find it. `focus_next` beside it still loads,
        // proving the block itself is fine and only the one word is gone.
        match load("keys { output { zoom z } }").unwrap_err() {
            ConfigError::KeyUnknownAction { scope, action, .. } => {
                assert_eq!(scope, "output");
                assert_eq!(action, "zoom");
            }
            other => panic!("expected KeyUnknownAction, got {other:?}"),
        }
        assert!(load("keys { output { focus_next z } }").is_ok());
    }

    #[test]
    fn the_retired_service_fire_action_fails_to_load_naming_itself() {
        // ADR-0083 §1.4 renamed the dashboard's `t` action `service_fire` → `service_run`,
        // with no alias (ADR-0069): a config still binding the old name fails to load with
        // the unknown-action error naming it, and the new name loads onto the same key.
        match load("keys { overview { service_fire t } }").unwrap_err() {
            ConfigError::KeyUnknownAction { scope, action, .. } => {
                assert_eq!(scope, "overview");
                assert_eq!(action, "service_fire");
            }
            other => panic!("expected KeyUnknownAction, got {other:?}"),
        }
        assert_eq!(
            keymap_of("keys { overview { service_run t } }")
                .action_for(Scope::Overview, chord("t")),
            Some("service_run")
        );
    }

    #[test]
    fn a_cross_block_steal_warns_and_the_loser_loses_the_key() {
        // AC: a cross-block key steal produces the new warning on the `✓` path, naming
        // both actions, and the loser really loses the key in the lowered map. Block 2
        // binds `service_start` to `x` — the default `service_stop`'s key.
        let (cfg, warnings) = load_with_warnings("keys { overview { service_start x } }").unwrap();
        let steal = warnings
            .iter()
            .find_map(|w| match w {
                ConfigWarning::KeySteal {
                    key, loser, winner, ..
                } => Some((key.clone(), loser.clone(), winner.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected a KeySteal warning in {warnings:?}"));
        assert_eq!(
            steal,
            (
                "x".to_string(),
                "service_stop".to_string(),
                "service_start".to_string()
            )
        );
        // The winner has `x`; the loser lost it (its default `x` is gone).
        assert_eq!(
            cfg.keymap.chords(Scope::Overview, "service_start"),
            &[chord("x")]
        );
        assert!(cfg
            .keymap
            .chords(Scope::Overview, "service_stop")
            .is_empty());
    }
}
