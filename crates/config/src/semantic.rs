//! Span-blind **semantic identity** over the loaded model (ADR-0028 amendment).
//!
//! Every model struct carries a source span — a `line`, sometimes a `file` — purely
//! for diagnostics, and those fields participate in the derived `PartialEq`. So a
//! plain `==` between two loaded [`Config`]s answers *"did the bytes that produced
//! these structs sit on the same lines?"*, not *"do these two configs behave the
//! same?"*. Inserting one comment at the top of a file makes every definition below
//! it compare unequal.
//!
//! [`StripSpans`] reduces a value to its **canonical semantic form** — it erases those
//! fields, and it sorts the lists whose order carries no meaning — and
//! [`semantically_eq`] compares two values so reduced. The reload path uses this to
//! decide whether a running service must be restarted to pick up the file: a comment, a
//! reflow, a blank line, a resorted `skills` list, or a reordered `env` block must never
//! earn that cost.
//!
//! [`SettingsTree`] already reaches for this notion (it hand-writes `PartialEq` to
//! exclude `block_line`) and so does `hash_settings` (it ignores entry lines); this
//! module is the same idea made total and applied to the whole model.
//!
//! An ordered field is canonicalized here only when its order is *documented* as
//! meaningless. `Agent.skills` is (ADR-0017 §3: resolve → link → grant is
//! order-independent, and shadowing is decided by search-root precedence, not list
//! position); env bindings are too (`Service.env` and `Step::InEnv.bindings` resolve
//! through a name-keyed `BTreeMap`, and a duplicate key is a load-time fault); a
//! [`SettingsTree`]'s entries are **not** — they are a lifecycle sequence — and neither
//! is a body's step list.
//!
//! Stripping is **lossy and one-way**: a stripped value is only ever compared, never
//! rendered in a diagnostic.
//!
//! ## The compile-time contract
//!
//! The walk is **total by construction**, not by discipline. Every mechanical type —
//! one whose canonical form is just "erase the spans, recurse into the rest" — carries
//! `#[derive(StripSpans)]` on its definition (in [`crate::model`]/[`crate::settings`]),
//! with a per-field `#[strip_spans(span)]` (reset this source span to its `Default`) or
//! `#[strip_spans(keep)]` (this scalar is semantic identity, leave it) where the
//! all-recurse default does not apply. A new field with no attribute expands to a
//! `strip_spans` call the field's scalar type does not implement, so **the crate does
//! not build** until it is classified; a new enum variant is forced into a `_`-less
//! `match` the same way. The derive replaces the old hand-written no-`..` destructure —
//! see [`afkd_config_derive`] for the codegen and its guarantee.
//!
//! The five impls that remain **hand-written below** are the genuinely non-mechanical
//! ones: [`Service`], [`Agent`], and [`AgentOverride`] *sort* an order-insensitive list
//! (env bindings, skills) as well as erasing spans; [`Step`] sorts `in_env` bindings and
//! nulls a `Fail.file`; and [`SettingsTree`] reaches through opaque accessors
//! (`clear_block_line`/`entries_mut`) rather than destructuring fields. Each carries the
//! reason it is special as its own comment. The three blanket impls (`Vec`/`Option`/
//! `Box`) below are real generic recursion the derive emits calls against.

use std::sync::Arc;

use crate::model::{Agent, AgentOverride, Service, Step};
use crate::settings::SettingsTree;

/// Reduce a value to its canonical semantic form: erase every source-span field (line
/// numbers, source-file paths), and sort every list whose order is not semantic (today,
/// the two `skills` lists and the two `env` binding lists — see the module docs). What is
/// left is the content.
///
/// Implemented for every type reachable from [`Config`]. See the module docs for the
/// exhaustiveness contract each impl upholds.
pub trait StripSpans {
    /// Canonicalize this value in place. Idempotent (sorting a sorted list is a no-op).
    fn strip_spans(&mut self);

    /// Canonicalize this value and return it — the by-value form, for call sites
    /// that own a clone.
    fn stripped(mut self) -> Self
    where
        Self: Sized,
    {
        self.strip_spans();
        self
    }
}

/// Whether `a` and `b` denote the same behaviour, ignoring **where** they were
/// written: the same comparison the derived `PartialEq` makes, with source lines and
/// file paths erased from both sides first.
///
/// The core stays vendor-blind here, so an opaque setting's *spelling* is still its
/// identity: `every "60s"` and `every "1m"` compare unequal, because only the trigger
/// provider knows `every` is a duration. The reload does not settle for that — it
/// canonicalizes the provider-**declared** duration keys first
/// ([`canonicalize_durations`](crate::canonicalize_durations)), so its comparison is by
/// value. Typed fields (a `timeout`, a `sleep`) are parsed and so compare by value here too.
pub fn semantically_eq<T: StripSpans + Clone + PartialEq>(a: &T, b: &T) -> bool {
    a.clone().stripped() == b.clone().stripped()
}

impl<T: StripSpans> StripSpans for Vec<T> {
    fn strip_spans(&mut self) {
        for item in self {
            item.strip_spans();
        }
    }
}

impl<T: StripSpans> StripSpans for Option<T> {
    fn strip_spans(&mut self) {
        if let Some(inner) = self {
            inner.strip_spans();
        }
    }
}

impl<T: StripSpans> StripSpans for Box<T> {
    fn strip_spans(&mut self) {
        (**self).strip_spans();
    }
}

impl StripSpans for Service {
    fn strip_spans(&mut self) {
        let Service {
            name: _,
            line,
            root: _,
            trigger,
            autostart: _,
            // Not a span: `persist_runs` governs every run (not just boot), so a reload
            // that flips it is a real definition change — kept (never zeroed) so the
            // running service is correctly marked stale and the next run honours it.
            persist_runs: _,
            // Not a span either: `stop_on_error` is baked into the retained runner at
            // build time, so a reload that flips it must rebuild the running service —
            // otherwise it would keep the old fault policy silently.
            stop_on_error: _,
            env,
            sandbox: _,
            // Not a span either: re-queueing a service (or dropping its lane) changes
            // what it may overlap with — and so does changing the level it waits at,
            // which decides who it goes ahead of — so the running service is genuinely
            // stale and adopts the new lane reference when it re-arms.
            queue: _,
            init,
            on_trigger,
            cleanup,
            // Not a span: a hook body is code the trigger runs, so an edited one marks the
            // running service stale like any other body.
            hooks,
            // Not a span: `group` (the service's namespace, ADR-0072) is part of the
            // service's qualified identity (`ns::name`). Re-namespacing changes the
            // qualified name, so the reconcile sees an orphan + a fresh add — not a
            // same-named service diverging — meaning `group` can never differ across a
            // reconcile.
            group: _,
            // A span-equivalent: unlike the namespace, `icon` is **cosmetic, not identity**. A
            // recoloured running service is the same definition, not a stale one, so it is
            // zeroed — which makes a recolour invisible to the reconcile verdict altogether,
            // never an orphan+re-add and never a drift.
            icon,
            // A span-equivalent for the same reason `icon` is: a `description` is prose
            // about the service, not part of what it does. A re-worded running service is
            // the same definition, not a stale one, so it is zeroed here and the reconcile
            // verdict never sees it.
            description,
            // Not a span: `instances 3 → auto` (or back) is a real definition change —
            // the copies stop being materialized at load and start being minted at run
            // time — so the running base is correctly marked stale and adopted by a
            // restart. Span-free already (no line, no file).
            pool: _,
        } = self;
        *line = 0;
        *icon = String::new();
        *description = String::new();
        trigger.strip_spans();
        env.strip_spans();
        // Not a span: env binding order is not semantic. The runtime resolves bindings
        // through a name-keyed `BTreeMap` (`system::service::resolve_env`) and a
        // duplicate key is a load-time fault (`ConfigError::DuplicateEnvKey`), so a
        // running service sees the same environment however the distinct-key bindings
        // were ordered. The sort is safe *because* keys are unique: two blocks sort
        // equal iff they are the same set of bindings iff they resolve to the same
        // environment, so it adds no false negative — a changed value or an
        // added/dropped binding still differs after the sort.
        env.sort_by(|a, b| a.name.cmp(&b.name));
        init.strip_spans();
        on_trigger.strip_spans();
        cleanup.strip_spans();
        hooks.strip_spans();
    }
}

impl StripSpans for Agent {
    fn strip_spans(&mut self) {
        let Agent {
            name: _,
            // Not a span: `namespace` is a pure function of the kept `name` — identity,
            // like `name` (ADR-0072 §1), so it is kept, not zeroed.
            namespace: _,
            line,
            worker_kind: _,
            timeout: _,
            skills,
            settings,
            // Not a span: the typed values as written, with no line, as a companion's.
            plugin_settings: _,
        } = self;
        *line = 0;
        // Not a span: skill order is not semantic (ADR-0017 §3), so it is sorted out of
        // the comparison. Duplicates are kept — `skills a a` is a different list.
        skills.sort();
        settings.strip_spans();
    }
}

impl StripSpans for AgentOverride {
    fn strip_spans(&mut self) {
        let AgentOverride {
            prompt,
            timeout: _,
            skills,
            worker,
        } = self;
        prompt.strip_spans();
        // As `StripSpans for Agent`, and inside the `Option`: `None` (inherit the
        // definition's list) and `Some([])` (clear it) are different overrides.
        // `variant_name` folds the same order out of the same list.
        if let Some(list) = skills {
            list.sort();
        }
        worker.strip_spans();
    }
}

impl StripSpans for Step {
    fn strip_spans(&mut self) {
        match self {
            Step::RunAgent { name: _, over } => over.strip_spans(),
            Step::RunWorkflow { name: _ } => {}
            Step::RunCmd {
                cmd: _,
                timeout: _,
                detached: _,
            } => {}
            Step::PathExists { path: _ } => {}
            Step::IsFile { path: _ } => {}
            Step::IsDir { path: _ } => {}
            Step::DeleteFile { path: _, props } => props.strip_spans(),
            Step::DeleteDir { path: _, props } => props.strip_spans(),
            Step::CreateDir { path: _, props } => props.strip_spans(),
            Step::RunPlugin {
                name: _,
                verb: _,
                props,
                line,
            } => {
                props.strip_spans();
                *line = 0;
            }
            Step::Break { line } => *line = 0,
            Step::AfkdQuit { line } => *line = 0,
            Step::AfkdReload { line } => *line = 0,
            // The lane and the **width** both survive the strip, deliberately — the
            // reason `Queue::parallelism` is `#[strip_spans(keep)]`: a stripped width
            // would make "change the step's number and reload" a silent no-op, since
            // `behaves_the_same` judges a reload on the stripped tree.
            Step::AfkdQueue {
                queue: _,
                parallelism: _,
                line,
            } => *line = 0,
            Step::AfkdLifecycle {
                action: _,
                target,
                wait: _,
                timeout: _,
                line,
            } => {
                target.strip_spans();
                *line = 0;
            }
            Step::InWorktree { rev: _, body } => body.strip_spans(),
            Step::InSandbox { name: _, body } => body.strip_spans(),
            Step::If {
                guard,
                body,
                else_body,
            } => {
                guard.strip_spans();
                body.strip_spans();
                else_body.strip_spans();
            }
            Step::Repeat { times: _, body } => body.strip_spans(),
            Step::Sleep { dur: _ } => {}
            Step::InParallel { body } => body.strip_spans(),
            Step::InEnv { bindings, body } => {
                bindings.strip_spans();
                // Same class as `Service.env`: the bindings resolve through a name-keyed
                // `BTreeMap` with a `DuplicateEnvKey` guard, so distinct-key order is
                // invisible to the running step. See `StripSpans for Service`.
                bindings.sort_by(|a, b| a.name.cmp(&b.name));
                body.strip_spans();
            }
            Step::Fail {
                reason: _,
                line,
                file,
            } => {
                *line = 0;
                *file = None;
            }
            // The IR's lines and file are spans like every other: a comment or a reflow
            // in a v2 file must not restart the service running it. The `Arc` is
            // shared with every clone of the model, so stripping copies it first.
            Step::Code { code } => Arc::make_mut(code).strip_lines(),
            // Dead post-expansion (the loop pass leaves no `Step::ForEach`); strip the
            // body and header line anyway so the walk stays total, not panicking.
            Step::ForEach {
                vars: _,
                map: _,
                body,
                line,
            } => {
                body.strip_spans();
                *line = 0;
            }
        }
    }
}

impl StripSpans for SettingsTree {
    fn strip_spans(&mut self) {
        // `block_line` is already excluded from `PartialEq`; zero it anyway so
        // "a stripped value carries no span at all" is total (the Debug backstop
        // in this module's tests relies on it).
        self.clear_block_line();
        for entry in self.entries_mut() {
            entry.strip_spans();
        }
    }
}

#[cfg(test)]
mod tests {
    //! Per-type: the span fields are zeroed and nothing but an order-insensitive list
    //! moves. Plus a Debug-scan backstop over a kitchen-sink config, which catches the
    //! one mistake the exhaustiveness contract cannot: an arm that binds a new span
    //! field and then forgets to zero it.
    //!
    //! The step kinds no v2 text lowers to (a v2 body is one [`Step::Code`]) are built
    //! in Rust, since their hand-written arms still have to strip.

    use std::path::PathBuf;
    use std::time::Duration;

    // The derive macro (macro namespace) alongside the trait `super::*` brings in (type
    // namespace) — the two share the name `StripSpans` but not the namespace. Used by
    // the by-construction fixtures in `derive_walks_a_field_with_no_hand_written_line`.
    use afkd_config_derive::StripSpans;

    use super::*;
    use crate::model::{
        AgentOverride, Config, EnvBinding, Guard, LifecycleAction, LifecycleTarget, Prompt,
        Workflow,
    };
    use crate::settings::{SettingsEntry, SettingsValue};
    use crate::testload;

    /// A one-file config.
    fn load_src(src: &str) -> Config {
        testload::v2(&[("daemon.afkd", src)])
    }

    /// Every span-bearing construct v2 lowers to, across two packages: the daemon's
    /// `runs_dir`, a sandbox, a queue with a capacity, an agent with settings and
    /// skills, a proc, services behind three trigger kinds with `instances`, `env` and
    /// every code slot, and an imported package's service.
    const KITCHEN_SINK: &str = r#"import "core"
import "core:daily"
import "core:fswatch"
import "core:interval"
import "vendor:claude"
import "workers"

daemon {
  runs_dir "/tmp/runs"
}

MODEL :: "opus"

strict :: sandbox {
  network   none
  read_only "/usr", "/etc/ssl"
}

heavy :: queue { capacity 2 }

coder :: agent(claude) {
  timeout 30m
  model   MODEL
  effort  high
  skills  "telegram", "kanban"
}

helper :: proc() {
  reply := coder <- "go — 日本語で"
  if !reply.ok { fail("coder: #{reply.error}") }
}

svc :: service(interval) {
  every     1m
  work_dir  "/repo"
  sandbox   strict
  queue     heavy
  priority  high
  instances 3
  env       { TOKEN: "t", LOG: "1" }

  on_start() {
    $ mkdir -p /tmp/x
  }

  on_run(run: core.Run) {
    helper()
  }

  on_stop() {
    $ rm -rf /tmp/x
  }
}

nightly :: service(daily) {
  at       "09:00"
  work_dir "/repo"

  on_run(run: core.Run) {
    $ echo nightly
  }
}

watch :: service(fswatch) {
  paths    "docs"
  debounce 500ms
  work_dir "/repo"

  on_run(run: core.Run, changes: list[string]) {
    $ make docs
  }
}
"#;

    /// The imported package of [`KITCHEN_SINK`]: a service whose group is its package.
    const WORKERS: &str = "import \"core\"\nimport \"core:interval\"\n\nbeat :: service(interval) {\n  every 1h\n\n  on_run(run: core.Run) {\n    $ echo 監視\n  }\n}\n";

    fn kitchen_sink() -> Config {
        testload::v2(&[
            ("daemon.afkd", KITCHEN_SINK),
            ("workers/workers.afkd", WORKERS),
        ])
    }

    /// The service of `cfg` named `name`.
    fn service<'a>(cfg: &'a Config, name: &str) -> &'a crate::model::Service {
        cfg.services
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no service {name}"))
    }

    /// The number of `line:` fields `debug` renders as something other than `0`.
    fn nonzero_lines(debug: &str) -> usize {
        debug
            .match_indices("line: ")
            .filter(|(at, _)| {
                let rest = &debug[at + "line: ".len()..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits != "0"
            })
            .count()
    }

    /// A config holding only a workflow of `steps`, for the step kinds no v2 text lowers
    /// to.
    fn workflow(line: usize, steps: Vec<Step>) -> Config {
        Config {
            workflows: vec![Workflow {
                name: "w".into(),
                namespace: String::new(),
                line,
                steps,
            }],
            ..Config::default()
        }
    }

    fn binding(name: &str, value: &str, line: usize) -> EnvBinding {
        EnvBinding {
            name: name.into(),
            value: value.into(),
            line,
        }
    }

    fn scalar(key: &str, value: &str, line: usize) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line,
            value: Some(SettingsValue::Scalar(value.into())),
            block: None,
        }
    }

    /// A stripped kitchen-sink config carries **no** span anywhere: its `Debug` shows
    /// every `line:` (and `block_line:`) as `0`, no `file:` naming the source, and no
    /// leftover source path. This is the backstop for "arm written, zeroing forgotten".
    #[test]
    fn stripping_erases_every_span_in_a_kitchen_sink_config() {
        // The scan is only worth anything if the un-stripped sink carries the spans it
        // looks for: non-zero lines and the source path.
        let raw = format!("{:?}", kitchen_sink());
        assert!(nonzero_lines(&raw) > 0, "the sink must carry real lines");
        assert!(
            raw.contains("daemon.afkd") && raw.contains("workers.afkd"),
            "the sink must carry its source paths"
        );

        let stripped = kitchen_sink().stripped();
        let debug = format!("{stripped:?}");

        // Every `line:`/`block_line:` field renders as `0`.
        assert_eq!(
            nonzero_lines(&debug),
            0,
            "a span survived stripping: {debug}"
        );
        // No source path survives (the `Sandbox.file` / `Code.file` spans).
        assert!(
            !debug.contains("daemon.afkd") && !debug.contains("workers.afkd"),
            "a source path survived stripping: {debug}"
        );
        // Semantic content is untouched: the sink still holds everything it loaded, the
        // three copies of `svc` included.
        assert_eq!(stripped.services.len(), 6);
        assert_eq!(stripped.agents[0].settings.scalar("model").unwrap(), "opus");
        let svc = service(&stripped, "svc.1");
        assert_eq!(svc.root, PathBuf::from("/repo"));
        assert_eq!(svc.sandbox.as_deref(), Some("strict"));
        // The lane is kept too, not zeroed: re-queueing a service (or dropping its lane)
        // changes what it may overlap with, so a reload must see it as stale.
        assert_eq!(svc.queue.as_ref().map(|q| q.name.as_str()), Some("heavy"));
        assert_eq!(stripped.queues[0].name, "heavy");
        // `group` (the service's package) is semantic identity, not a span, so it
        // survives stripping.
        assert_eq!(service(&stripped, "workers.beat").group, "workers");
    }

    /// `strip_spans` is idempotent — stripping a stripped value changes nothing.
    #[test]
    fn stripping_is_idempotent() {
        let once = kitchen_sink().stripped();
        let twice = once.clone().stripped();
        assert_eq!(once, twice);
    }

    const ONE_SERVICE: &str = "import \"core\"\nimport \"core:interval\"\n\na :: service(interval) {\n  every 1m\n\n  on_run(run: core.Run) {\n    $ echo x\n  }\n}\n";

    /// The whole point: a comment inserted above a definition moves every line below
    /// it, so the derived `PartialEq` says "different" while `semantically_eq` says
    /// "same".
    #[test]
    fn a_comment_drifts_the_derived_eq_but_not_the_semantic_one() {
        let plain = load_src(ONE_SERVICE);
        let commented = load_src(&format!("// a note — 注記\n\n{ONE_SERVICE}"));
        assert_ne!(plain, commented, "the derived Eq compares source lines");
        assert!(semantically_eq(&plain, &commented));
    }

    /// A real edit still compares unequal: stripping erases spans and canonicalizes
    /// order-insensitive content, never content itself.
    #[test]
    fn a_real_edit_is_not_semantically_equal() {
        let before = load_src(ONE_SERVICE);
        let after = load_src(&ONE_SERVICE.replace("echo x", "echo y"));
        assert!(!semantically_eq(&before, &after));
    }

    /// Per-type spot checks: each span field is zeroed, each neighbouring field kept.
    #[test]
    fn each_type_zeroes_its_own_spans() {
        let cfg = kitchen_sink().stripped();

        let svc = service(&cfg, "svc.0");
        assert_eq!(svc.line, 0);
        assert_eq!(svc.trigger.line, 0);
        assert_eq!(svc.trigger.kind, "interval");
        let token = svc.env.iter().find(|b| b.name == "TOKEN").expect("TOKEN");
        assert_eq!((token.line, token.value.as_str()), (0, "t"));

        let sandbox = &cfg.sandboxes[0];
        assert_eq!(sandbox.line, 0);
        assert_eq!(sandbox.file, PathBuf::new());
        assert_eq!(sandbox.name, "strict");

        let agent = &cfg.agents[0];
        assert_eq!(agent.line, 0);
        assert_eq!(agent.settings.entries()[0].line, 0);
        assert_eq!(agent.settings.block_line(), 0);

        let wf = &cfg.workflows[0];
        assert_eq!(wf.line, 0);
        let Step::Code { code } = &wf.steps[0] else {
            panic!("expected a code step, got {:?}", wf.steps[0]);
        };
        assert_eq!(
            (code.line, code.file.as_path()),
            (0, PathBuf::new().as_path())
        );

        assert_eq!(cfg.runs_dir.as_ref().unwrap().line, 0);
        assert_eq!(cfg.runs_dir.as_ref().unwrap().value, "/tmp/runs");
    }

    /// The nested-body span carriers — `Step::Fail`'s `line`/`file`, `Step::AfkdQuit`,
    /// `Step::AfkdLifecycle`, an `in_env` binding and the guard's boxed step — are
    /// reached through the recursion, not just the top level.
    #[test]
    fn nested_step_spans_are_reached() {
        let fail = Step::Fail {
            reason: Some("nope — 失敗".into()),
            line: 14,
            file: Some(PathBuf::from("/home/ops/.config/afkd/daemon.afkd")),
        };
        let guard = Guard::And(
            Box::new(Guard::Cmd(Box::new(Step::IsFile { path: "/a".into() }))),
            Box::new(Guard::Not(Box::new(Guard::Cmd(Box::new(
                Step::DeleteFile {
                    path: "/b".into(),
                    props: SettingsTree::from_entries(vec![scalar("force", "true", 12)]),
                },
            ))))),
        );
        let mut cfg = workflow(
            10,
            vec![
                Step::If {
                    guard,
                    body: vec![Step::Repeat {
                        times: 2,
                        body: vec![Step::InParallel {
                            body: vec![Step::Break { line: 13 }],
                        }],
                    }],
                    else_body: vec![Step::InWorktree {
                        rev: "origin/main".into(),
                        body: vec![Step::InEnv {
                            bindings: vec![binding("LOG", "1", 13)],
                            body: vec![fail],
                        }],
                    }],
                },
                Step::AfkdLifecycle {
                    action: LifecycleAction::Stop,
                    target: LifecycleTarget::SelfService,
                    wait: None,
                    timeout: None,
                    line: 15,
                },
                Step::AfkdQuit { line: 16 },
            ],
        );
        cfg.strip_spans();
        let debug = format!("{cfg:?}");
        assert_eq!(
            nonzero_lines(&debug),
            0,
            "a span survived stripping: {debug}"
        );

        let run = &cfg.workflows[0].steps;
        let Step::If { else_body, .. } = &run[0] else {
            panic!("expected an if step, got {:?}", run[0]);
        };
        let Step::InWorktree { body, .. } = &else_body[0] else {
            panic!("expected in_worktree");
        };
        let Step::InEnv { bindings, body } = &body[0] else {
            panic!("expected in_env");
        };
        assert_eq!(bindings[0].line, 0);
        assert!(
            matches!(
                &body[0],
                Step::Fail {
                    line: 0,
                    file: None,
                    ..
                }
            ),
            "{:?}",
            body[0]
        );
        assert!(matches!(run[1], Step::AfkdLifecycle { line: 0, .. }));
        assert!(matches!(run[2], Step::AfkdQuit { line: 0 }));
    }

    /// A guard's boxed command step is reached through the recursion: its prop bag's
    /// entry lines are zeroed, so the same guard written lower in the file is
    /// semantically identical.
    #[test]
    fn guard_operands_are_stripped() {
        let guarded = |path: &str, line: usize| {
            workflow(
                line,
                vec![Step::If {
                    guard: Guard::Cmd(Box::new(Step::DeleteDir {
                        path: path.into(),
                        props: SettingsTree::from_entries(vec![scalar("recurse", "true", line)]),
                    })),
                    body: vec![Step::RunCmd {
                        cmd: "echo x".into(),
                        timeout: None,
                        detached: false,
                    }],
                    else_body: Vec::new(),
                }],
            )
        };
        let top = guarded("/tmp/媒体", 3);
        let pushed_down = guarded("/tmp/媒体", 5);
        assert_ne!(top, pushed_down, "the derived Eq compares source lines");
        assert!(semantically_eq(&top, &pushed_down));

        // The guard's leaf is real content, not a span: changing it drifts.
        assert!(!semantically_eq(&top, &guarded("/tmp/other", 3)));
    }

    /// An agent **definition**'s skill order is not semantic (ADR-0017 §3): the same
    /// names in another order are the same agent. A *changed* list still is not.
    #[test]
    fn a_reordered_definition_skill_list_is_semantically_equal() {
        let agent = |skills: &str| {
            load_src(&format!(
                "import \"vendor:claude\"\n\ncoder :: agent(claude) {{\n  skills {skills}\n}}\n"
            ))
        };
        let one_two = agent("\"one\", \"二\"");
        assert_ne!(
            one_two,
            agent("\"二\", \"one\""),
            "the derived Eq compares list order"
        );
        assert!(semantically_eq(&one_two, &agent("\"二\", \"one\"")));
        // Sorted, not ignored: an added or dropped skill is a real edit.
        assert!(!semantically_eq(
            &one_two,
            &agent("\"one\", \"二\", \"three\"")
        ));
        assert!(!semantically_eq(&one_two, &agent("\"one\"")));
    }

    /// The same for a call-site **override**, reached through `StripSpans for Step`'s
    /// `RunAgent` recursion — the other of the two skill lists the model carries. Nested
    /// in a workflow body, so the recursion is what does the work.
    #[test]
    fn a_reordered_override_skill_list_is_semantically_equal() {
        let over = |skills: Option<&[&str]>| {
            workflow(
                2,
                vec![Step::RunAgent {
                    name: "coder".into(),
                    over: AgentOverride {
                        prompt: Prompt::Inline("go".into()),
                        timeout: Some(Duration::from_secs(60)),
                        skills: skills.map(|s| s.iter().map(|s| s.to_string()).collect()),
                        worker: SettingsTree::from_entries(vec![scalar("effort", "high", 3)]),
                    },
                }],
            )
        };
        let one_two = over(Some(&["one", "二"]));
        assert_ne!(
            one_two,
            over(Some(&["二", "one"])),
            "the derived Eq compares list order"
        );
        assert!(semantically_eq(&one_two, &over(Some(&["二", "one"]))));
        assert!(!semantically_eq(
            &one_two,
            &over(Some(&["one", "二", "three"]))
        ));
        // `Some([])` (clear the list) is not `None` (inherit it): the sort stays inside
        // the `Option`. The two overrides are otherwise the same worker tree.
        assert!(!semantically_eq(&over(Some(&[])), &over(None)));
    }

    /// A service-level `env` map's binding order is not semantic: distinct keys resolve
    /// through a name-keyed `BTreeMap`, so a swapped order is the same environment. A
    /// *changed value* or an *added/dropped binding* still is a real edit. The lowering
    /// writes the map in key order, so the swapped order is made by hand.
    #[test]
    fn a_reordered_service_env_block_is_semantically_equal() {
        let svc = |env: &str| {
            load_src(
                &ONE_SERVICE.replace("  every 1m\n", &format!("  every 1m\n  env {{ {env} }}\n")),
            )
        };
        let a_b = svc("A: \"1\", B: \"2 — 二\"");
        let mut b_a = a_b.clone();
        b_a.services[0].env.reverse();
        assert_ne!(a_b, b_a, "the derived Eq compares binding order");
        assert!(semantically_eq(&a_b, &b_a));
        // Sorted, not ignored: a changed value, or an added/dropped binding, still differs.
        assert!(!semantically_eq(&a_b, &svc("A: \"1\", B: \"9\"")));
        assert!(!semantically_eq(
            &a_b,
            &svc("A: \"1\", B: \"2 — 二\", C: \"3\"")
        ));
        assert!(!semantically_eq(&a_b, &svc("A: \"1\"")));
    }

    /// The same for a body-level `in_env` block, reached through `StripSpans for Step`'s
    /// `InEnv` recursion — the other of the two env binding lists the model carries.
    #[test]
    fn a_reordered_in_env_block_is_semantically_equal() {
        let step = |bindings: &[(&str, &str)]| {
            workflow(
                1,
                vec![Step::InEnv {
                    bindings: bindings
                        .iter()
                        .enumerate()
                        .map(|(i, (name, value))| binding(name, value, i + 2))
                        .collect(),
                    body: vec![Step::RunCmd {
                        cmd: "echo x".into(),
                        timeout: None,
                        detached: false,
                    }],
                }],
            )
        };
        let a_b = step(&[("A", "1"), ("B", "2 — 二")]);
        assert_ne!(
            a_b,
            step(&[("B", "2 — 二"), ("A", "1")]),
            "the derived Eq compares binding order"
        );
        assert!(semantically_eq(&a_b, &step(&[("B", "2 — 二"), ("A", "1")])));
        assert!(!semantically_eq(&a_b, &step(&[("A", "1"), ("B", "9")])));
        assert!(!semantically_eq(&a_b, &step(&[("A", "1")])));
    }

    /// The exhaustiveness contract now holds **by construction**. These two
    /// fixtures use the very derive the model types carry, and the author hand-writes
    /// **no** walk line for the `direct`/`listed` nested fields — yet stripping still
    /// reaches every span through them. Adding a field that impls `StripSpans` cannot
    /// silently escape the walk; the only way to make it compile without a walk is to
    /// classify it `span` or `keep`.
    ///
    /// The compile-time half a runtime test cannot itself assert: a field with **no**
    /// attribute whose type is a scalar (e.g. adding `probe: usize` to `Leaf` below)
    /// fails to build, because the derive emits `StripSpans::strip_spans(&mut …)` and no
    /// scalar (`usize`/`String`/`PathBuf`/`Duration`/`bool`) implements `StripSpans` by
    /// design — that build error is what forces the classification.
    #[test]
    fn derive_walks_a_field_with_no_hand_written_line() {
        // The nested type: a span to zero and a semantic scalar to keep.
        #[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
        struct Leaf {
            #[strip_spans(span)]
            line: usize,
            #[strip_spans(keep)]
            label: String,
        }

        // The outer type carries two nested `StripSpans`-bearing fields — one direct, one
        // in a `Vec` (the blanket impl) — with **no** hand-written walk line for either.
        #[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
        struct Nest {
            #[strip_spans(span)]
            line: usize,
            #[strip_spans(keep)]
            label: String,
            direct: Leaf,
            listed: Vec<Leaf>,
        }

        // Adversarial keep values: multi-line, wide/combining unicode — stripping must
        // preserve them byte-for-byte, not just an ASCII placeholder.
        let outer_label = "café ▸ 世界\nsecond line";
        let mut nest = Nest {
            line: 42,
            label: outer_label.into(),
            direct: Leaf {
                line: 7,
                label: "ünïcödé".into(),
            },
            listed: vec![
                Leaf {
                    line: 3,
                    label: "首".into(),
                },
                Leaf {
                    line: 9,
                    label: String::new(),
                },
            ],
        };
        nest.strip_spans();

        // The outer span is zeroed; the outer semantic scalar is preserved verbatim.
        assert_eq!(nest.line, 0);
        assert_eq!(nest.label, outer_label);
        // The direct nested field was reached with no author-written line: span zeroed,
        // keep kept.
        assert_eq!(nest.direct.line, 0);
        assert_eq!(nest.direct.label, "ünïcödé");
        // Every entry of the nested `Vec` was reached through the blanket recursion.
        assert!(nest.listed.iter().all(|leaf| leaf.line == 0));
        assert_eq!(
            nest.listed
                .iter()
                .map(|l| l.label.as_str())
                .collect::<Vec<_>>(),
            ["首", ""]
        );

        // Idempotent, like the real impls: a second strip changes nothing.
        let once = nest.clone();
        nest.strip_spans();
        assert_eq!(nest, once);
    }
}
