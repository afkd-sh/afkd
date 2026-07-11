//! The run context threaded through a workflow, plus path resolution.
//!
//! These are pure value transforms: this is a leaf module the seam traits sit
//! above (ADR-0005 decision 8). Prompt *reading* (which needs the
//! [`crate::filesystem::FileSystem`] seam) lives with the interpreter, not here,
//! so this module performs no I/O and depends on no effectful seam. The lone
//! exception is [`RunContext::resolve_path_expanded`], which reads the process
//! environment for run-time `$VAR` expansion (ADR-0057); the substitution grammar
//! itself is factored into the pure, injected-lookup [`expand_run_vars`] so only
//! that one thin method touches ambient state. `expand_run_vars` is `pub` because
//! two sibling seams outside this crate inject their own child-visible lookup into
//! the same grammar (ADR-0057 Seam 2): `afkd_sandbox::compose` (sandbox binds) and
//! `ServiceRunner::context_for` (`work_dir` + scratch anchor). The lookup is
//! always injected, so the function stays pure wherever it is called.
//!
//! It does **carry** the two fire-and-forget seam handles a step reaches the
//! supervisor through — [`ReportHandle`] out (ADR-0024) and [`ControlHandle`] in
//! (ADR-0052 §5) — both opaque Null Objects here. The control handle makes
//! [`crate::control`] a `use`-dependency of this module, and because a
//! [`crate::control::ServiceControl`] recipe names a
//! [`SupervisedService`](crate::supervisor::SupervisedService), the *module* graph
//! closes a cycle back through [`crate::supervisor`]. That is a type cycle behind
//! pointer indirection, not a layering one: nothing here calls up, and the
//! conceptual arrow still points into this module.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::control::ControlHandle;
use crate::log::{stdio_sink, CapturedOutput, LogSink, LogStream};
use crate::report::ReportHandle;
use crate::sandbox::{SandboxPolicy, SandboxStack};
use crate::sync::StopToken;
use crate::worktree::BackingStore;

/// A unique token naming one run (used for the per-run worktree branch and for
/// per-run identity in logs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunToken(String);

impl RunToken {
    /// Build a token from `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The token as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The environment variable naming the per-run scratch directory
/// ([`RunContext::scratch_dir`]) for every child a step spawns. Exported by the
/// supervisor for **every** trigger kind (ADR-0050 §5), so a prompt or `run_cmd`
/// can anchor a path at the run's scratch dir regardless of how the run fired.
/// The single workspace definition — vendor triggers used to each carry their
/// own copy.
pub const ENV_SCRATCH_DIR: &str = "AFKD_SCRATCH_DIR";

/// The small context every step threads through: where the steps run, the
/// per-run scratch directory, the run's token, and environment values added to
/// any child the step spawns.
///
/// `Debug` is hand-written (not derived) because the `log` sink is an
/// `Arc<dyn LogSink>` — the trait carries only `Send + Sync`, so it is not `Debug`
/// (the same reason [`ReportHandle`] hand-writes its `Debug`).
#[derive(Clone)]
pub struct RunContext {
    /// The directory steps run in (switched to the copy inside a worktree body).
    pub working_dir: PathBuf,
    /// The per-run scratch directory (outside any worktree copy).
    pub scratch_dir: PathBuf,
    /// The token uniquely naming this run.
    pub run_token: RunToken,
    /// Environment values merged on top of a child's environment (added values
    /// win on a name clash).
    pub extra_env: BTreeMap<String, String>,
    /// The confinement **stack** applied to spawns this run makes (ADR-0011 §7):
    /// the containment chain of attachments. Carried as **structural context**
    /// beside `working_dir`, exactly as the worker path carries it on its task —
    /// so the `run_cmd` shell spawn reaches the same chokepoint. Opaque here; an
    /// **empty** stack means unsandboxed (the deliberate default, ADR-0011 §2).
    pub sandbox: SandboxStack,
    /// The **backing store** reachable to spawns inside the current worktree body
    /// (ADR-0015 §5/§6): the store directories a confined spawn must reach to
    /// persist its work, granted read-write alongside `working_dir`, with the
    /// adapter's read-only carve-outs. Empty outside a worktree body (and on the
    /// base context); `in_worktree` stamps the copy's store here for the body's
    /// extent, exactly as it switches `working_dir`. Carried as **structural
    /// context** and **blindly** — the engine names no VCS path; the worktree
    /// adapter decided the contents (ADR-0015 §5).
    pub backing_store: BackingStore,
    /// The run's cooperative [`StopToken`] — per-run state, beside `run_token`
    /// (ADR-0009 §8). The supervisor mints one stop per service loop and the
    /// trigger stamps it onto the per-run context here, so a step can both
    /// **observe** stop (cooperative cancellation, e.g. a future interruptible
    /// `sleep`, ADR-0009 §7) and **signal** a scoped child stop (sibling
    /// cancellation under a future `in_parallel`, ADR-0009 §4).
    ///
    /// This is **prerequisite plumbing** (ADR-0009 Slice A): it is reachable but
    /// no current step reads it, so behavior is unchanged. A context built
    /// without one (`new`) carries a fresh, un-flipped token — never `None`, so a
    /// step never has to handle an absent stop.
    pub stop: StopToken,
    /// The run's observer handle (ADR-0024), beside `stop` as another leaf seam
    /// carried in the context. Defaults to a zero-cost [`ReportHandle::noop`]; the
    /// supervisor's [`ReportingRunner`](crate::supervisor::ReportingRunner) stamps
    /// the real, service-bound handle onto the per-fire/per-body context, and the
    /// interpreter reads it to emit per-step breadcrumbs. With the no-op default no
    /// event is observed, so behavior is unchanged.
    pub report: ReportHandle,
    /// The run's **write-side** control handle (ADR-0052 §5), the exact mirror of
    /// `report`: where the observer carries events *out* of the run, this carries
    /// per-service commands *in* to the supervisor. Defaults to a detached
    /// [`ControlHandle::noop`]; the supervisor's
    /// [`ReportingRunner`](crate::supervisor::ReportingRunner) stamps the real handle onto
    /// the per-fire/per-body context — on **both** the headless and interactive paths,
    /// because the supervisor mints that channel itself.
    ///
    /// The per-service lifecycle verbs (`afkd_stop`, `afkd_start`, …) write it. A command
    /// a step enqueues is **never re-entrant** — enqueue-and-return keeps the dispatch off
    /// this thread — but it is not deferred past this fire either: the select loop and the
    /// service thread are concurrent (ADR-0052 §6, as amended). A `wait true` step blocks
    /// on the completion handle [`ControlHandle::send_awaiting`] hands back.
    pub control: ControlHandle,
    /// The **name of the service this run belongs to** (ADR-0052 §6), so a step can name
    /// its own service — the `self` operand of the per-service lifecycle verbs — when it
    /// writes to [`control`](Self::control). Stamped by the same
    /// [`ReportingRunner`](crate::supervisor::ReportingRunner); `None` outside a
    /// supervised service (a bare `run_workflow`, `load`, `doctor`), where there is no
    /// `self` to resolve.
    pub service: Option<String>,
    /// The run's log sink (ADR-0027), beside `report` as another leaf seam carried in
    /// the context. Defaults to the console [`stdio_sink`](crate::log::stdio_sink) (so a
    /// context built without one prints diagnostics to stderr byte-for-byte, exactly as
    /// the old `eprintln!` did). The wiring stamps the per-service capturing sink here
    /// in interactive mode, so a per-fire diagnostic — e.g. the skill-prepare
    /// `link`/`flatten-collision` warnings — routes into the service's scrollback
    /// instead of corrupting the alternate screen. Reads only on those diagnostic
    /// paths; every other step is unaffected.
    pub log: Arc<dyn LogSink>,
    /// Where a `run_agent` fire's child stdout/stderr is captured plus the rendered
    /// `[name]` prefix to stamp on each line (ADR-0027). Distinct from `log` (which
    /// carries per-step **diagnostics**): this is the **bulk child-output** capture a
    /// worker streams its pipes through, so an agent's output lands in the service's
    /// scrollback aligned with the `run_cmd` path. Defaults to `None` (headless: the
    /// worker drains its pipes as before, no streaming); the per-service runner stamps
    /// the capturing payload here in interactive mode, and the interpreter copies it
    /// onto the `WorkerTask`. Read only on the `run_agent` path; every other step is
    /// unaffected.
    pub captured_output: Option<CapturedOutput>,
    /// The run's per-service **narration** channel (the service-log overhaul): the
    /// `{sink, prefix}` pair the interpreter frames its tagged `[RUN]`/`[OK]`/…
    /// start/result lines through ([`CapturedOutput::emit`]). Distinct from
    /// `captured_output` only in role — both are the same per-service stamped sink —
    /// but carried in **both** modes (headless and interactive), so narration reaches
    /// the console under `afkd run` and the scrollback under the TUI alike. Defaults
    /// to `None` (a context without a narration channel simply emits nothing), so the
    /// existing unit tests are unaffected; the per-service runner stamps it from the
    /// same sink it hands the command runner. Read only on the narration paths.
    pub narration: Option<CapturedOutput>,
}

impl std::fmt::Debug for RunContext {
    /// Print every field plus a placeholder for the `log` sink (an
    /// `Arc<dyn LogSink>`, which is not `Debug`) — the hand impl that field forces.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunContext")
            .field("working_dir", &self.working_dir)
            .field("scratch_dir", &self.scratch_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env)
            .field("sandbox", &self.sandbox)
            .field("backing_store", &self.backing_store)
            .field("stop", &self.stop)
            .field("report", &self.report)
            .field("control", &self.control)
            .field("service", &self.service)
            .field("log", &"<log-sink>")
            .field("captured_output", &"<captured-output>")
            .field("narration", &"<narration>")
            .finish()
    }
}

impl RunContext {
    /// Build a context with no extra environment.
    pub fn new(
        working_dir: impl Into<PathBuf>,
        scratch_dir: impl Into<PathBuf>,
        run_token: RunToken,
    ) -> Self {
        Self {
            working_dir: working_dir.into(),
            scratch_dir: scratch_dir.into(),
            run_token,
            extra_env: BTreeMap::new(),
            sandbox: SandboxStack::default(),
            backing_store: BackingStore::default(),
            stop: StopToken::new(),
            report: ReportHandle::noop(),
            control: ControlHandle::noop(),
            service: None,
            log: stdio_sink(),
            captured_output: None,
            narration: None,
        }
    }

    /// A copy of this context carrying `log` as the run's log sink (ADR-0027). The
    /// wiring stamps the per-service capturing sink here so a per-fire diagnostic (e.g.
    /// the skill-prepare warnings) routes into the service's scrollback in interactive
    /// mode; left the console [`stdio_sink`](crate::log::stdio_sink) unless stamped, so
    /// headless output is byte-for-byte unchanged.
    pub fn with_log(mut self, log: Arc<dyn LogSink>) -> Self {
        self.log = log;
        self
    }

    /// A copy of this context carrying `narration` as the run's per-service narration
    /// channel (the service-log overhaul). The per-service runner stamps the same
    /// stamped sink it hands the command runner here — in **both** modes — so the
    /// interpreter's tagged start/result lines land in the same ring as the command
    /// runner's. Left `None` unless stamped, so a context built without one emits no
    /// narration.
    pub fn with_narration(mut self, narration: Option<CapturedOutput>) -> Self {
        self.narration = narration;
        self
    }

    /// Emit one best-effort diagnostic `msg` on stderr through the run's
    /// [`log`](Self::log) sink (ADR-0027), appending the trailing newline an
    /// `eprintln!` would. Under the default console sink this is byte-for-byte the old
    /// `eprintln!`; under an interactive capturing sink it lands in the service's
    /// scrollback rather than corrupting the alternate screen. Never blocks, never
    /// panics, never faults the fire.
    pub fn log_diagnostic(&self, msg: &str) {
        self.log
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
    }

    /// A copy of this context carrying `report` as the run's observer handle
    /// (ADR-0024). The supervisor's reporting decorator stamps the service-bound
    /// handle here onto the per-fire/per-body context so the interpreter can emit
    /// per-step breadcrumbs. Left a no-op unless stamped, exactly as `with_stop`
    /// leaves the stop a fresh token.
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// A copy of this context carrying `control` as the run's write-side control handle
    /// (ADR-0052 §5) — the mirror of [`with_report`](Self::with_report). The supervisor's
    /// reporting decorator stamps its own attached handle here onto the per-fire/per-body
    /// context so a lifecycle step can enqueue a per-service command. Left detached (a
    /// no-op) unless stamped, exactly as `with_report` leaves the report a no-op.
    pub fn with_control(mut self, control: ControlHandle) -> Self {
        self.control = control;
        self
    }

    /// A copy of this context carrying `service` as the name of the service this run
    /// belongs to (ADR-0052 §6), so a step can resolve `self`. Stamped beside
    /// [`with_control`](Self::with_control) by the same decorator; left `None` outside a
    /// supervised service.
    pub fn with_service(mut self, service: impl Into<String>) -> Self {
        self.service = Some(service.into());
        self
    }

    /// A copy of this context carrying `stop` as the run's cooperative stop
    /// token (ADR-0009 §8). The trigger calls this to stamp the per-service-loop
    /// stop the supervisor minted onto the base context before firing a run, so
    /// steps reach the same token a graceful shutdown flips. Left as a fresh
    /// un-flipped token unless stamped.
    pub fn with_stop(mut self, stop: StopToken) -> Self {
        self.stop = stop;
        self
    }

    /// A copy of this context carrying `sandbox` as its confinement stack
    /// (ADR-0011 §7). Left empty (unsandboxed) unless the wiring assembled one.
    pub fn with_sandbox(mut self, sandbox: SandboxStack) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// A copy of this context with `policy` pushed onto the confinement stack as
    /// the new **innermost** attachment (ADR-0015 §2). This realizes the lexical
    /// nesting → meet composition: an `in_sandbox NAME { … }` scope pushes its
    /// resolved policy for the body's dynamic extent, so the effective policy at a
    /// spawn inside the body is the meet of every enclosing scope (ADR-0011 §2).
    /// The push is **key-blind** — it only moves an opaque attachment onto the
    /// stack; the meet over the stack is the `afkd-sandbox` algebra's job.
    pub fn with_pushed_sandbox(&self, policy: SandboxPolicy) -> Self {
        let mut sandbox = self.sandbox.clone();
        sandbox.0.push(policy);
        Self {
            sandbox,
            ..self.clone()
        }
    }

    /// A copy of this context with the working directory switched to `dir`
    /// (used when a worktree body runs inside an isolated copy; the scratch
    /// directory deliberately still points outside it).
    pub fn with_working_dir(&self, dir: impl Into<PathBuf>) -> Self {
        Self {
            working_dir: dir.into(),
            ..self.clone()
        }
    }

    /// A copy of this context carrying `backing_store` as the store reachable to
    /// spawns in the current worktree body (ADR-0015 §5/§6). `in_worktree` stamps
    /// the copy's store here (beside switching the working dir) so every spawn the
    /// body makes — `run_cmd` and `run_agent` alike — grants the store read-write
    /// with the adapter's read-only carve-outs. Empty (no extra store) unless
    /// stamped; carried blindly, like `working_dir`.
    pub fn with_backing_store(&self, backing_store: BackingStore) -> Self {
        Self {
            backing_store,
            ..self.clone()
        }
    }

    /// A copy of this context with `additions` merged on top of `extra_env`, the
    /// **additions winning** a name clash (ADR-0023). Immutable — the parent context
    /// is untouched, so leaving an `in_env` body restores the prior environment
    /// simply by dropping the child context (pop-by-shadowing, like
    /// [`Self::with_pushed_sandbox`]).
    pub fn with_env(&self, additions: &BTreeMap<String, String>) -> Self {
        let mut extra_env = self.extra_env.clone();
        for (name, value) in additions {
            extra_env.insert(name.clone(), value.clone());
        }
        Self {
            extra_env,
            ..self.clone()
        }
    }

    /// Resolve a path reference: a path is taken **literally** — kept as-is if
    /// absolute, otherwise anchored to the working directory. There is no token
    /// rewriting; `.afkd` (afkd's own runtime dir name) is a plain literal
    /// like any other path component, never substituted for the scratch dir.
    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            self.working_dir.join(path)
        }
    }

    /// Resolve a **path operand**, expanding run-time `$VAR`/`${NAME}` references
    /// (ADR-0057) before the pure [`Self::resolve_path`] anchoring.
    ///
    /// Variables resolve from [`Self::extra_env`] (the service `env {}` block plus
    /// the afkd-injected run vars like `AFKD_SCRATCH_DIR`) layered over the process
    /// environment, **`extra_env` winning** a name clash — "whatever the child would
    /// see", mirroring `command.rs`'s `.envs(ctx.extra_env)` over the inherited env.
    /// A *named* but undefined variable is a hard `Err` (a typo'd `$AFKD_SCRATH_DIR`
    /// must not resolve somewhere wrong).
    ///
    /// This is the single seam through which path operands pick up run-time
    /// expansion. The complete set of consumers routing through here is
    /// `predicate_flow` (`path_exists`/`is_file`/`is_dir`), `delete_file`,
    /// `delete_dir`, `create_dir`, and `resolve_prompt` (`prompt_file`); a new
    /// path-operand step MUST call this, not [`Self::resolve_path`] directly.
    pub fn resolve_path_expanded(&self, raw: &str) -> Result<PathBuf, String> {
        let expanded = expand_run_vars(raw, |name| {
            self.extra_env
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
        })?;
        Ok(self.resolve_path(&expanded))
    }
}

/// True for a `$NAME` first character: `[A-Za-z_]`.
fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

/// True for a `$NAME` continuation character: `[A-Za-z0-9_]`.
fn is_name_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Look one variable up, turning an undefined *named* variable into a hard error
/// that renders as `$NAME` (ADR-0057 decision 2 — no silent-empty).
fn resolve_var(name: &str, lookup: &impl Fn(&str) -> Option<String>) -> Result<String, String> {
    lookup(name).ok_or_else(|| format!("undefined variable ${name}"))
}

/// Expand run-time `$VAR`/`${NAME}` references in a value string (ADR-0057).
///
/// A single left-to-right scan producing a new `String`; a value with no `$`
/// short-circuits to an owned copy. The grammar mirrors sh closely enough to be
/// unsurprising:
///
/// - `$NAME` — a greedy `[A-Za-z_][A-Za-z0-9_]*`, looked up via `lookup`.
/// - `${NAME}` — the same name, delimited so it can abut a following name char
///   (`${A}B`). An empty `${}` or an unterminated `${NAME` is a hard error.
/// - `$$` — a literal `$` (mirrors the load-time `@@{` doubling convention).
/// - A `$` that is not `$$`, not `${`, and not followed by a name-start char
///   passes through as a **literal `$`** (`$5`, `price$`, a trailing `$`).
///
/// `lookup` is injected, so this function reads no ambient state and is pure — it
/// is the shared grammar three run-time expansion seams reuse (ADR-0057): the
/// path-operand seam [`RunContext::resolve_path_expanded`], the sandbox bind seam
/// (`afkd_sandbox::compose`), and the `work_dir` + scratch-anchor seam
/// (`ServiceRunner::context_for`). Each injects its own child-visible `lookup`;
/// `expand_run_vars` itself still touches no ambient state. `lookup` returning
/// `None` for a named variable is a hard `Err` naming it.
pub fn expand_run_vars(
    raw: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    // Fast path: no sigil, no work — hand back an owned copy unchanged.
    if !raw.contains('$') {
        return Ok(raw.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            // `$$` → a literal `$`.
            Some('$') => {
                chars.next();
                out.push('$');
            }
            // `${NAME}` → the delimited name.
            Some('{') => {
                chars.next();
                let mut name = String::new();
                let mut closed = false;
                for nc in chars.by_ref() {
                    if nc == '}' {
                        closed = true;
                        break;
                    }
                    name.push(nc);
                }
                if !closed {
                    return Err(format!("unterminated `${{` in `{raw}`"));
                }
                if name.is_empty() {
                    return Err(format!("empty `${{}}` in `{raw}`"));
                }
                out.push_str(&resolve_var(&name, &lookup)?);
            }
            // `$NAME` → a greedy name, but only when a name-start char follows.
            Some(&c0) if is_name_start(c0) => {
                let mut name = String::new();
                while let Some(&nc) = chars.peek() {
                    if is_name_continue(nc) {
                        name.push(nc);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push_str(&resolve_var(&name, &lookup)?);
            }
            // A bare `$` (end of string, or before a non-name char) is literal.
            _ => out.push('$'),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn ctx() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    #[test]
    fn resolve_path_anchors_relative_to_working_dir() {
        let c = ctx();
        assert_eq!(c.resolve_path("plan.md"), Path::new("/work/plan.md"));
    }

    #[test]
    fn resolve_path_anchors_dot_afkd_literally_not_to_scratch() {
        // `.afkd` is afkd's runtime dir name, not a scratch shorthand: a
        // relative `.afkd/...` path anchors to the working dir verbatim — it is
        // NOT rewritten to the scratch directory.
        let c = ctx();
        assert_eq!(
            c.resolve_path(".afkd/note.txt"),
            Path::new("/work/.afkd/note.txt")
        );
    }

    #[test]
    fn resolve_path_leaves_literal_home_afkd_substring_untouched() {
        // A user-written absolute path mentioning `.afkd` stays exactly as
        // written (no scratch substitution anywhere in the string).
        let c = ctx();
        assert_eq!(
            c.resolve_path("/home/u/.afkd/afkd.conf"),
            Path::new("/home/u/.afkd/afkd.conf")
        );
    }

    #[test]
    fn new_context_carries_a_fresh_unflipped_stop() {
        // The default stop is reachable and not flipped: a step can observe it
        // without ever having to handle an absent token.
        assert!(!ctx().stop.is_stopped());
    }

    #[test]
    fn with_stop_shares_the_runs_token() {
        // Stamping the run's stop makes the context observe a later flip: this is
        // exactly how a trigger routes the supervisor's stop into the run.
        let stop = StopToken::new();
        let c = ctx().with_stop(stop.clone());
        assert!(!c.stop.is_stopped());
        stop.stop();
        assert!(c.stop.is_stopped(), "the context sees the run's stop flip");
    }

    #[test]
    fn new_context_carries_a_noop_report() {
        // The default report handle is reachable and inert: a step always has a
        // handle to call and a `{:?}` of the context still formats (the hand Debug
        // impl on ReportHandle keeps the RunContext derive compiling).
        let c = ctx();
        c.report.fire_started(); // a no-op: does not panic, records nothing
        let shown = format!("{c:?}");
        assert!(shown.contains("report"));
    }

    #[test]
    fn with_report_survives_the_other_builders() {
        // A stamped report handle propagates through the `..self.clone()` builders
        // (with_stop / with_pushed_sandbox) for free: the field is carried forward
        // exactly as `working_dir`/`sandbox` are.
        use crate::report::{ReportHandle, Reporter};
        use std::sync::{Arc, Mutex};
        struct Rec(Mutex<Vec<String>>);
        impl Reporter for Rec {
            fn service_armed(&self, _: &str) {}
            fn service_paused(&self, _: &str, _: bool) {}
            fn service_stopping(&self, _: &str) {}
            fn fire_started(&self, s: &str) {
                self.0.lock().unwrap().push(s.to_string());
            }
            fn step_entered(&self, _: &str, _: &str) {}
            fn fire_ok(&self, _: &str, _: std::time::Duration) {}
            fn fire_failed(&self, _: &str, _: &str, _: std::time::Duration) {}
            fn agent_finished(&self, _: &str, _: Option<u32>, _: Option<u64>, _: Option<f64>) {}
            fn service_error(&self, _: &str, _: &str) {}
            fn service_crashed(&self, _: &str, _: &str) {}
        }
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        let c = ctx()
            .with_report(ReportHandle::new(rec.clone(), "svc"))
            .with_stop(StopToken::new())
            .with_pushed_sandbox(SandboxPolicy::new(afkd_config::SettingsTree::default()));
        c.report.fire_started();
        assert_eq!(*rec.0.lock().unwrap(), vec!["svc".to_string()]);
    }

    #[test]
    fn new_context_carries_a_detached_control_and_no_service() {
        // The write-side mirror of `new_context_carries_a_noop_report`: the default
        // handle is reachable and inert, there is no `self` to resolve outside a
        // supervised service, and the hand `Debug` prints both fields.
        let c = ctx();
        assert!(!c.control.is_attached());
        assert!(c.service.is_none());
        // A no-op: does not panic, reaches no supervisor.
        c.control
            .send(crate::control::ServiceControl::Stop("svc".into()));
        let shown = format!("{c:?}");
        assert!(shown.contains("control"), "{shown}");
        assert!(shown.contains("service"), "{shown}");
    }

    #[test]
    fn with_control_and_with_service_survive_the_other_builders() {
        // A stamped control handle + identity propagate through the `..self.clone()`
        // builders exactly as `report` does — so a step deep inside an `in_sandbox` body
        // still reaches the supervisor and still knows which service it is.
        use crate::control::{control_channel, ControlHandle, ServiceControl};
        let (sender, rx) = control_channel();
        let c = ctx()
            .with_control(ControlHandle::new(sender))
            .with_service("svc")
            .with_stop(StopToken::new())
            .with_pushed_sandbox(SandboxPolicy::new(afkd_config::SettingsTree::default()));

        assert_eq!(c.service.as_deref(), Some("svc"));
        assert!(c.control.is_attached());
        c.control.send(ServiceControl::Restart {
            name: c.service.clone().unwrap(),
        });
        assert!(
            matches!(rx.recv().unwrap().command, ServiceControl::Restart { name } if name == "svc")
        );
    }

    #[test]
    fn resolve_path_keeps_absolute() {
        let c = ctx();
        assert_eq!(c.resolve_path("/etc/hosts"), Path::new("/etc/hosts"));
    }

    #[test]
    fn with_env_merges_additions_over_extra_env_child_wins() {
        // `with_env` clones, merges additions on top (additions win a clash), and
        // leaves the parent untouched (ADR-0023).
        let mut base = ctx();
        base.extra_env.insert("KEEP".into(), "base".into());
        base.extra_env.insert("SHADOW".into(), "base".into());
        let mut additions = BTreeMap::new();
        additions.insert("SHADOW".into(), "child".into());
        additions.insert("NEW".into(), "added".into());
        let child = base.with_env(&additions);
        // Child sees the base var, the added var, and the addition winning the clash.
        assert_eq!(child.extra_env.get("KEEP").unwrap(), "base");
        assert_eq!(child.extra_env.get("NEW").unwrap(), "added");
        assert_eq!(child.extra_env.get("SHADOW").unwrap(), "child");
        // The parent is untouched — pop-by-shadowing restores it when the child drops.
        assert_eq!(base.extra_env.get("SHADOW").unwrap(), "base");
        assert!(!base.extra_env.contains_key("NEW"));
    }

    /// A fixed lookup for the pure `expand_run_vars` grammar tests.
    fn lookup(name: &str) -> Option<String> {
        match name {
            "A" => Some("alpha".into()),
            "B" => Some("beta".into()),
            "AFKD_SCRATCH_DIR" => Some("/scratch/run".into()),
            _ => None,
        }
    }

    #[test]
    fn expand_run_vars_no_sigil_is_identity() {
        assert_eq!(expand_run_vars("plan/ok.md", lookup).unwrap(), "plan/ok.md");
        assert_eq!(expand_run_vars("", lookup).unwrap(), "");
    }

    #[test]
    fn expand_run_vars_bare_and_braced_names() {
        // `$NAME` greedy, `${NAME}` delimited, both looked up.
        assert_eq!(expand_run_vars("$A", lookup).unwrap(), "alpha");
        assert_eq!(expand_run_vars("${A}", lookup).unwrap(), "alpha");
        // A glued path suffix ends the bare name at `/`.
        assert_eq!(expand_run_vars("$A/x", lookup).unwrap(), "alpha/x");
        // Braces let a name abut a following name-continue char.
        assert_eq!(expand_run_vars("${A}B", lookup).unwrap(), "alphaB");
        // Two vars in one string.
        assert_eq!(expand_run_vars("$A-$B", lookup).unwrap(), "alpha-beta");
        // The headline case.
        assert_eq!(
            expand_run_vars("$AFKD_SCRATCH_DIR/plan.ok", lookup).unwrap(),
            "/scratch/run/plan.ok"
        );
    }

    #[test]
    fn expand_run_vars_literal_dollars() {
        // `$$` collapses to one literal `$`.
        assert_eq!(expand_run_vars("$$A", lookup).unwrap(), "$A");
        // A `$` before a non-name-start char (or at end) stays literal.
        assert_eq!(expand_run_vars("$5", lookup).unwrap(), "$5");
        assert_eq!(expand_run_vars("price$", lookup).unwrap(), "price$");
        assert_eq!(expand_run_vars("a$/b", lookup).unwrap(), "a$/b");
    }

    #[test]
    fn expand_run_vars_undefined_is_a_hard_error() {
        let err = expand_run_vars("$MISSING/x", lookup).unwrap_err();
        assert_eq!(err, "undefined variable $MISSING");
        let err = expand_run_vars("${MISSING}", lookup).unwrap_err();
        assert_eq!(err, "undefined variable $MISSING");
    }

    #[test]
    fn expand_run_vars_malformed_braces_error() {
        assert!(expand_run_vars("${}", lookup)
            .unwrap_err()
            .contains("empty"));
        assert!(expand_run_vars("${A", lookup)
            .unwrap_err()
            .contains("unterminated"));
    }

    #[test]
    fn resolve_path_expanded_reads_extra_env_over_process_env() {
        // `extra_env` carries the per-run vars; an absolute expansion passes through
        // `resolve_path` unchanged, a relative one anchors to the working dir.
        let mut c = ctx();
        c.extra_env
            .insert("AFKD_SCRATCH_DIR".into(), "/scratch/run".into());
        assert_eq!(
            c.resolve_path_expanded("$AFKD_SCRATCH_DIR/plan.ok")
                .unwrap(),
            Path::new("/scratch/run/plan.ok")
        );
        assert_eq!(
            c.resolve_path_expanded("${AFKD_SCRATCH_DIR}/plan.ok")
                .unwrap(),
            Path::new("/scratch/run/plan.ok")
        );
    }

    #[test]
    fn resolve_path_expanded_faults_on_undefined() {
        let c = ctx();
        let err = c
            .resolve_path_expanded("$AFKD_DEFINITELY_UNSET_VAR_XYZ/x")
            .unwrap_err();
        assert_eq!(err, "undefined variable $AFKD_DEFINITELY_UNSET_VAR_XYZ");
    }
}
