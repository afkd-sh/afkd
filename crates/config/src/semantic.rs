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
//! Every pattern in this module destructures **all** fields by name, and every
//! `match` lists **all** variants. There is no `..` and no `_ =>` arm anywhere below.
//! A new model field or a new [`Step`] variant must therefore be classified here — as
//! a span to erase or as semantic content to keep — or the crate does not build. That
//! compiler check is the whole point of the verbosity; do not "tidy" it away.

use std::path::PathBuf;

use crate::model::{
    Agent, AgentOverride, BindSetting, Config, EnvBinding, Guard, LifecycleTarget, Prompt,
    RunsDirSetting, Sandbox, Service, Step, TopSetting, Trigger, Workflow,
};
use crate::settings::{SettingsEntry, SettingsTree, SettingsValue};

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

impl StripSpans for Config {
    fn strip_spans(&mut self) {
        let Config {
            workflows,
            services,
            agents,
            sandboxes,
            runs_dir,
            bind,
            top,
            // The keymap carries no source span (its bindings are static action names
            // and parsed chords, no lines), so there is nothing to strip — but it IS
            // semantic identity: a rebound key is a genuine config change a reload must
            // notice, so it stays in the equality comparison.
            keymap: _,
        } = self;
        workflows.strip_spans();
        services.strip_spans();
        agents.strip_spans();
        sandboxes.strip_spans();
        runs_dir.strip_spans();
        bind.strip_spans();
        top.strip_spans();
    }
}

impl StripSpans for RunsDirSetting {
    fn strip_spans(&mut self) {
        let RunsDirSetting { value: _, line } = self;
        *line = 0;
    }
}

impl StripSpans for BindSetting {
    fn strip_spans(&mut self) {
        let BindSetting {
            settings,
            password_none: _,
            line,
        } = self;
        *line = 0;
        settings.strip_spans();
    }
}

impl StripSpans for TopSetting {
    fn strip_spans(&mut self) {
        let TopSetting { settings, line } = self;
        *line = 0;
        settings.strip_spans();
    }
}

impl StripSpans for Workflow {
    fn strip_spans(&mut self) {
        let Workflow {
            name: _,
            // Not a span: `namespace` is a pure function of the kept `name` — identity,
            // like `name` (ADR-0072 §1), so it is kept, not zeroed.
            namespace: _,
            line,
            steps,
        } = self;
        *line = 0;
        steps.strip_spans();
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
            // Not a span: `persist_runs` governs every fire (not just boot), so a reload
            // that flips it is a real definition change — kept (never zeroed) so the
            // running service is correctly marked stale and the next fire honours it.
            persist_runs: _,
            env,
            sandbox: _,
            init,
            on_trigger,
            cleanup,
            // Not a span: `group` (the service's namespace, ADR-0072) is part of the
            // service's qualified identity (`ns::name`). Re-namespacing changes the
            // qualified name, so the reconcile sees an orphan + a fresh add — not a
            // same-named service diverging — meaning `group` can never differ across a
            // reconcile.
            group: _,
            // A span-equivalent: unlike the namespace, `icon` is **cosmetic, not identity**. A
            // recoloured running service is the same definition, not a stale one, so it is
            // zeroed — a changed icon then rides a `Changed` metadata drift (via
            // `wire_meta`), never an orphan+re-add.
            icon,
        } = self;
        *line = 0;
        *icon = String::new();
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
        } = self;
        *line = 0;
        // Not a span: skill order is not semantic (ADR-0017 §3), so it is sorted out of
        // the comparison. Duplicates are kept — `skills a a` is a different list.
        skills.sort();
        settings.strip_spans();
    }
}

impl StripSpans for Sandbox {
    fn strip_spans(&mut self) {
        let Sandbox {
            name: _,
            // Not a span: `namespace` is a pure function of the kept `name` — identity,
            // like `name` (ADR-0072 §1), so it is kept, not zeroed.
            namespace: _,
            line,
            file,
            policy,
            order,
        } = self;
        *line = 0;
        // A sandbox's `file` is a span too: the same policy spliced through a
        // different `include` is the same policy.
        *file = PathBuf::new();
        // `order` is a load-time provenance span (like `file`): the same policy spliced
        // at a different merged position is the same policy.
        *order = 0;
        policy.strip_spans();
    }
}

impl StripSpans for Trigger {
    fn strip_spans(&mut self) {
        let Trigger {
            kind: _,
            line,
            settings,
        } = self;
        *line = 0;
        settings.strip_spans();
    }
}

impl StripSpans for EnvBinding {
    fn strip_spans(&mut self) {
        let EnvBinding {
            name: _,
            value: _,
            line,
        } = self;
        *line = 0;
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

impl StripSpans for Prompt {
    fn strip_spans(&mut self) {
        // Span-free: a prompt is text, wherever it was written.
        match self {
            Prompt::Inline(_) | Prompt::File(_) | Prompt::Empty => {}
        }
    }
}

impl StripSpans for LifecycleTarget {
    fn strip_spans(&mut self) {
        // Span-free: a target is `self` or a service name.
        match self {
            LifecycleTarget::SelfService | LifecycleTarget::Named(_) => {}
        }
    }
}

impl StripSpans for Guard {
    fn strip_spans(&mut self) {
        match self {
            Guard::Cmd(step) => step.strip_spans(),
            Guard::Not(inner) => inner.strip_spans(),
            Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
                lhs.strip_spans();
                rhs.strip_spans();
            }
        }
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
            Step::Break { line } => *line = 0,
            Step::AfkdQuit { line } => *line = 0,
            Step::AfkdReload { line } => *line = 0,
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

impl StripSpans for SettingsEntry {
    fn strip_spans(&mut self) {
        let SettingsEntry {
            key: _,
            line,
            value,
            block,
        } = self;
        *line = 0;
        value.strip_spans();
        block.strip_spans();
    }
}

impl StripSpans for SettingsValue {
    fn strip_spans(&mut self) {
        // Span-free: an opaque scalar or list of atoms.
        match self {
            SettingsValue::Scalar(_) | SettingsValue::List(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    //! Per-type: the span fields are zeroed and nothing but an order-insensitive list
    //! moves. Plus a Debug-scan backstop over a kitchen-sink config, which catches the
    //! one mistake the exhaustiveness contract cannot: an arm that binds a new span
    //! field and then forgets to zero it.

    use super::*;
    use crate::loader::MemoryLoader;
    use crate::resolve::ConfigLoader;

    fn load_src(src: &str) -> Config {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .load()
            .expect("valid config")
    }

    /// Every span-bearing construct the grammar can produce, in one file.
    const KITCHEN_SINK: &str = r#"
        runs_dir "/tmp/runs"
        const MODEL opus

        sandbox strict { network none }
        agent coder { timeout 30s; worker claude { model @MODEL } }
        workflow helper {
          run_agent coder { prompt "go"; worker { effort high } }
          break
        }

        service workers::svc {
          work_dir "/repo"
          trigger interval { every 1m }
          sandbox strict
          env { TOKEN "t" }
          init {
            in_sandbox strict { run_workflow helper }
            create_dir "/tmp/x" { create_parents true }
          }
          run {
            if is_file "/a" && not path_exists "/b" {
              times 2 { in_parallel { run_cmd "true" } }
            } else {
              in_worktree origin/main { in_env { LOG "1" } { fail "nope" } }
            }
            sleep 1s
            afkd_stop self
          }
          cleanup {
            delete_file "/tmp/x" { force true }
            delete_dir "/tmp/y" { recurse true }
            is_dir "/tmp"
            afkd_quit
          }
        }
    "#;

    /// A stripped kitchen-sink config carries **no** span anywhere: its `Debug` shows
    /// every `line:` (and `block_line:`) as `0`, no `file:` naming the source, and no
    /// leftover source path. This is the backstop for "arm written, zeroing forgotten".
    #[test]
    fn stripping_erases_every_span_in_a_kitchen_sink_config() {
        // The scan is only worth anything if the un-stripped sink carries the spans it
        // looks for: a non-zero line and the source path.
        let raw = format!("{:?}", load_src(KITCHEN_SINK));
        assert!(raw.contains("line: 6"), "the sink must carry real lines");
        assert!(
            raw.contains("afkd.conf"),
            "the sink must carry a source path"
        );

        let stripped = load_src(KITCHEN_SINK).stripped();
        let debug = format!("{stripped:?}");

        // Every `line:`/`block_line:` field renders as `0`.
        for (at, _) in debug.match_indices("line: ") {
            let rest = &debug[at + "line: ".len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            assert_eq!(
                digits, "0",
                "a non-zero span survived stripping: ...{rest:.40}"
            );
        }
        // No source path survives (the `Sandbox.file` / `Step::Fail.file` spans).
        assert!(
            !debug.contains("afkd.conf"),
            "a source path survived stripping: {debug}"
        );
        // Semantic content is untouched: the sink still holds everything it loaded.
        assert_eq!(stripped.services.len(), 1);
        assert_eq!(stripped.agents[0].settings.scalar("model").unwrap(), "opus");
        assert_eq!(stripped.services[0].root, PathBuf::from("/repo"));
        assert_eq!(stripped.services[0].sandbox.as_deref(), Some("strict"));
        // `group` (the service's namespace, ADR-0072) is semantic identity, not a span,
        // so it survives stripping.
        assert_eq!(stripped.services[0].group, "workers");
    }

    /// `strip_spans` is idempotent — stripping a stripped value changes nothing.
    #[test]
    fn stripping_is_idempotent() {
        let once = load_src(KITCHEN_SINK).stripped();
        let twice = once.clone().stripped();
        assert_eq!(once, twice);
    }

    /// The whole point: a comment inserted above a definition moves every line below
    /// it, so the derived `PartialEq` says "different" while `semantically_eq` says
    /// "same".
    #[test]
    fn a_comment_drifts_the_derived_eq_but_not_the_semantic_one() {
        let plain = load_src("service a { trigger interval { } run { run_cmd \"x\" } }\n");
        let commented =
            load_src("# a note\n\nservice a { trigger interval { } run { run_cmd \"x\" } }\n");
        assert_ne!(plain, commented, "the derived Eq compares source lines");
        assert!(semantically_eq(&plain, &commented));
    }

    /// A real edit still compares unequal: stripping erases spans and canonicalizes
    /// order-insensitive content, never content itself.
    #[test]
    fn a_real_edit_is_not_semantically_equal() {
        let before = load_src("service a { trigger interval { } run { run_cmd \"x\" } }\n");
        let after = load_src("service a { trigger interval { } run { run_cmd \"y\" } }\n");
        assert!(!semantically_eq(&before, &after));
    }

    /// Per-type spot checks: each span field is zeroed, each neighbouring field kept.
    #[test]
    fn each_type_zeroes_its_own_spans() {
        let cfg = load_src(KITCHEN_SINK).stripped();

        let svc = &cfg.services[0];
        assert_eq!(svc.line, 0);
        assert_eq!(svc.trigger.line, 0);
        assert_eq!(svc.trigger.kind, "interval");
        assert_eq!(svc.env[0].line, 0);
        assert_eq!(svc.env[0].name, "TOKEN");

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
        assert!(matches!(wf.steps[1], Step::Break { line: 0 }));

        assert_eq!(cfg.runs_dir.as_ref().unwrap().line, 0);
        assert_eq!(cfg.runs_dir.as_ref().unwrap().value, "/tmp/runs");
    }

    /// The nested-body span carriers — `Step::Fail`'s `line`/`file`,
    /// `Step::AfkdQuit`, `Step::AfkdLifecycle`, and the guard's boxed step —
    /// are reached through the recursion, not just the top level.
    #[test]
    fn nested_step_spans_are_reached() {
        let cfg = load_src(KITCHEN_SINK).stripped();
        let run = &cfg.services[0].on_trigger;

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
        assert!(matches!(run[2], Step::AfkdLifecycle { line: 0, .. }));

        let cleanup = &cfg.services[0].cleanup;
        assert!(matches!(cleanup[3], Step::AfkdQuit { line: 0 }));
    }

    /// A guard's boxed command step is reached through the recursion: its prop bag's
    /// entry lines are zeroed, so the same guard written lower in the file is
    /// semantically identical.
    #[test]
    fn guard_operands_are_stripped() {
        let guarded = |lead: &str| {
            load_src(&format!(
                "{lead}service a {{\n  trigger none\n  run {{\n    if is_file \"/a\" && not path_exists \"/b\" {{ run_cmd \"x\" }}\n  }}\n}}\n"
            ))
        };
        let top = guarded("");
        let pushed_down = guarded("# a note\n\n");
        assert_ne!(top, pushed_down, "the derived Eq compares source lines");
        assert!(semantically_eq(&top, &pushed_down));

        // The guard's leaf is real content, not a span: changing it drifts.
        let other = load_src(
            "service a {\n  trigger none\n  run {\n    if is_file \"/a\" && not path_exists \"/c\" { run_cmd \"x\" }\n  }\n}\n",
        );
        assert!(!semantically_eq(&top, &other));
    }

    /// An agent **definition**'s skill order is not semantic (ADR-0017 §3): the same
    /// names in another order are the same agent. A *changed* list still is not.
    #[test]
    fn a_reordered_definition_skill_list_is_semantically_equal() {
        let agent = |skills: &str| {
            load_src(&format!("agent coder {{ worker claude {{ {skills} }} }}\nservice a {{ trigger none; run {{ run_agent coder }} }}\n"))
        };
        let one_two = agent("skills one two");
        assert_ne!(
            one_two,
            agent("skills two one"),
            "the derived Eq compares list order"
        );
        assert!(semantically_eq(&one_two, &agent("skills two one")));
        // Sorted, not ignored: an added or dropped skill is a real edit.
        assert!(!semantically_eq(&one_two, &agent("skills one two three")));
        assert!(!semantically_eq(&one_two, &agent("skills one")));
    }

    /// The same for a call-site **override**, reached through `StripSpans for Step`'s
    /// `RunAgent` recursion — the other of the two skill lists the model carries. Nested
    /// in a workflow body, so the recursion is what does the work.
    #[test]
    fn a_reordered_override_skill_list_is_semantically_equal() {
        let over = |skills: &str| {
            load_src(&format!(
                "agent coder {{ worker claude {{ model opus }} }}\nworkflow w {{ run_agent coder {{ worker {{ {skills} }} }} }}\n"
            ))
        };
        let one_two = over("skills one two");
        assert_ne!(
            one_two,
            over("skills two one"),
            "the derived Eq compares list order"
        );
        assert!(semantically_eq(&one_two, &over("skills two one")));
        assert!(!semantically_eq(&one_two, &over("skills one two three")));
        // `Some([])` (clear the list) is not `None` (inherit it): the sort stays inside
        // the `Option`. The two overrides are otherwise the same worker tree.
        assert!(!semantically_eq(
            &over("effort high; skills"),
            &over("effort high")
        ));
    }

    /// A service-level `env` block's binding order is not semantic: distinct keys resolve
    /// through a name-keyed `BTreeMap`, so a swapped order is the same environment. A
    /// *changed value* or an *added/dropped binding* still is a real edit.
    #[test]
    fn a_reordered_service_env_block_is_semantically_equal() {
        let svc = |env: &str| {
            load_src(&format!(
                "service a {{ trigger none; env {{ {env} }} run {{ run_cmd \"x\" }} }}\n"
            ))
        };
        let a_b = svc("A \"1\"; B \"2\"");
        assert_ne!(
            a_b,
            svc("B \"2\"; A \"1\""),
            "the derived Eq compares binding order"
        );
        assert!(semantically_eq(&a_b, &svc("B \"2\"; A \"1\"")));
        // Sorted, not ignored: a changed value, or an added/dropped binding, still differs.
        assert!(!semantically_eq(&a_b, &svc("A \"1\"; B \"9\"")));
        assert!(!semantically_eq(&a_b, &svc("A \"1\"; B \"2\"; C \"3\"")));
        assert!(!semantically_eq(&a_b, &svc("A \"1\"")));
    }

    /// The same for a body-level `in_env` block, reached through `StripSpans for Step`'s
    /// `InEnv` recursion — the other of the two env binding lists the model carries.
    #[test]
    fn a_reordered_in_env_block_is_semantically_equal() {
        let step = |env: &str| {
            load_src(&format!(
                "service a {{ trigger none; run {{ in_env {{ {env} }} {{ run_cmd \"x\" }} }} }}\n"
            ))
        };
        let a_b = step("A \"1\"; B \"2\"");
        assert_ne!(
            a_b,
            step("B \"2\"; A \"1\""),
            "the derived Eq compares binding order"
        );
        assert!(semantically_eq(&a_b, &step("B \"2\"; A \"1\"")));
        assert!(!semantically_eq(&a_b, &step("A \"1\"; B \"9\"")));
        assert!(!semantically_eq(&a_b, &step("A \"1\"")));
    }
}
