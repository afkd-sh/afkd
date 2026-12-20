//! Span-blind semantic identity over the loaded model. Every model struct carries source
//! spans for diagnostics, so a plain `==` would make one inserted comment restart every
//! service below it. [`StripSpans`] erases those fields and sorts the lists whose order
//! means nothing, and the reload compares the results to decide what must restart.
//! Stripping is one-way: a stripped value is only ever compared.
//!
//! The walk is total by construction: every mechanical type derives `StripSpans`, and an
//! unclassified new field does not build. [`Service`] and [`Agent`] are written by hand
//! because they also sort an order-insensitive list.

use std::path::PathBuf;
use std::sync::Arc;

use crate::model::{Agent, Service};

/// Reduces a value to its canonical semantic form: erases every source-span field and sorts
/// every list whose order is not semantic.
pub trait StripSpans {
    /// Canonicalizes this value in place; idempotent.
    fn strip_spans(&mut self);

    /// Canonicalizes this value and returns it.
    #[must_use]
    fn stripped(mut self) -> Self
    where
        Self: Sized,
    {
        self.strip_spans();
        self
    }
}

/// Whether `a` and `b` denote the same behaviour, ignoring where they were written. An
/// opaque setting's spelling is still its identity (`60s` is not `1m`) unless the reload
/// first canonicalizes the provider-declared duration keys.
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
        #[expect(
            clippy::unneeded_field_pattern,
            reason = "the destructure is exhaustive, so a new field does not build until it is handled"
        )]
        let Self {
            name: _,
            // Not a span: part of the identity, so a service moved to another configuration
            // is an orphan and an add.
            configuration: _,
            line,
            // A span too: the same service written in another file of its package is the
            // same service.
            file,
            root: _,
            trigger,
            autostart: _,
            // Not a span: it governs every run, so flipping it makes the service stale.
            persist_runs: _,
            // Not a span: baked into the retained runner, so flipping it needs a rebuild.
            stop_on_error: _,
            env,
            sandbox: _,
            // Not a span: the lane and the level decide what the service may overlap with.
            queue: _,
            init,
            on_trigger,
            cleanup,
            // Not a span: a hook body is code the trigger runs.
            hooks,
            // Not a span: the namespace is part of the qualified identity, so it can never
            // differ across a reconcile; a re-namespaced service is an orphan and an add.
            group: _,
            // Cosmetic, not identity, so zeroed: a re-wording is never stale, and the reload's
            // wire-metadata diff carries the new sentence to the card.
            description,
            // Not a span: `n(3) → n(4)` changes when copies exist.
            pool: _,
            // Not a span: changing a pattern changes which machines of a configuration hold
            // the copy, and how many it may have there.
            on: _,
        } = self;
        *line = 0;
        *file = PathBuf::new();
        *description = String::new();
        trigger.strip_spans();
        env.strip_spans();
        // Not a span: binding order is not semantic, and keys are unique (a duplicate is
        // a load fault), so sorting equal sets compares equal and nothing else does.
        env.sort_by(|a, b| a.name.cmp(&b.name));
        init.strip_spans();
        on_trigger.strip_spans();
        cleanup.strip_spans();
        hooks.strip_spans();
    }
}

impl StripSpans for Agent {
    fn strip_spans(&mut self) {
        #[expect(
            clippy::unneeded_field_pattern,
            reason = "the destructure is exhaustive, so a new field does not build until it is handled"
        )]
        let Self {
            name: _,
            // Not a span: part of the identity.
            configuration: _,
            // Not a span: a pure function of the kept `name`.
            namespace: _,
            line,
            // A span too: the same agent written in another file of its package is the same
            // agent.
            file,
            worker_kind: _,
            timeout: _,
            skills,
            settings,
            // Not a span: the typed values as written, with no line.
            plugin_settings: _,
            // Not a span: a type, with no line.
            reply: _,
            // Not a span: each tool's shapes and texts, and its proc by identity.
            tools: _,
            // Not a span: the kind's declaration.
            declared: _,
        } = self;
        *line = 0;
        *file = PathBuf::new();
        // Skill order is not semantic, so it is sorted; duplicates are kept.
        skills.sort();
        settings.strip_spans();
    }
}

impl StripSpans for Arc<crate::ir::Code> {
    fn strip_spans(&mut self) {
        // The `Arc` is shared with every clone of the model, so it is copied first.
        Self::make_mut(self).strip_lines();
    }
}

/// Per-type: the span fields are zeroed and nothing but an order-insensitive list
/// moves. Plus a Debug-scan backstop over a kitchen-sink config, which catches the
/// one mistake the exhaustiveness contract cannot: an arm that binds a new span
/// field and then forgets to zero it.
#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    // The derive macro (macro namespace) alongside the trait `super::*` brings in (type
    // namespace) — the two share the name `StripSpans` but not the namespace. Used by
    // the by-construction fixtures in `derive_walks_a_field_with_no_hand_written_line`.
    use afkd_lang_derive::StripSpans;

    use super::*;
    use crate::model::Config;
    use crate::testload;

    /// A one-file config.
    fn load_src(src: &str) -> Config {
        testload::config(&[("daemon.afk", src)])
    }

    /// Every span-bearing construct the lowering reaches, across two packages: the daemon's
    /// `runs_dir`, a sandbox, a queue with a capacity, an agent with settings and
    /// skills, a proc, services behind three trigger kinds with `instances`, `env` and
    /// every code slot, and an imported package's service.
    const KITCHEN_SINK: &str = r#"import "afkd"
import "svc:daily"
import "svc:fswatch"
import "svc:interval"
import "ai:claude"
import "workers"

daemon {
  runs_dir "/tmp/runs"
}

MODEL :: "opus"

strict :: jail {
  network   []
  read_only "/usr", "/etc/ssl"
}

heavy :: queue { capacity 2 }

coder :: agent(claude) {
  timeout 30m
  model   MODEL
  effort  High
  skills  "telegram", "kanban"
}

helper :: proc() {
  match ask coder("go — 日本語で") {
    Ok(_) => { }
    Err(e) => fail("coder: #{e.message}")
  }
}

svc :: service(interval) {
  every     1m
  work_dir  "/repo"
  jail      strict
  queue     heavy(priority=High)
  instances n(3)
  env       { TOKEN: "t", LOG: "1" }

  on_start proc() {
    $ mkdir -p /tmp/x
  }

  on_run proc(run: afkd.Run) {
    helper()
  }

  on_stop proc() {
    $ rm -rf /tmp/x
  }
}

nightly :: service(daily) {
  at       "09:00"
  work_dir "/repo"

  on_run proc(run: afkd.Run) {
    $ echo nightly
  }
}

watch :: service(fswatch) {
  paths    "docs"
  debounce 500ms
  work_dir "/repo"

  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;

    /// The imported package of [`KITCHEN_SINK`]: a service whose group is its package.
    const WORKERS: &str = "import \"afkd\"\nimport \"svc:interval\"\n\nbeat :: service(interval) {\n  every 1h\n\n  on_run proc(run: afkd.Run) {\n    $ echo 監視\n  }\n}\n";

    fn kitchen_sink() -> Config {
        testload::config(&[
            ("daemon.afk", KITCHEN_SINK),
            ("workers/workers.afk", WORKERS),
        ])
    }

    /// The service of `cfg` named `name`.
    fn service<'a>(cfg: &'a Config, name: &str) -> &'a Service {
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

    /// A stripped kitchen-sink config carries **no** span anywhere: its `Debug` shows
    /// every `line:` as `0`, no `file:` naming the source, and no
    /// leftover source path. This is the backstop for "arm written, zeroing forgotten".
    #[test]
    fn stripping_erases_every_span_in_a_kitchen_sink_config() {
        // The scan is only worth anything if the un-stripped sink carries the spans it
        // looks for: non-zero lines and the source path.
        let raw = format!("{:?}", kitchen_sink());
        assert!(nonzero_lines(&raw) > 0, "the sink must carry real lines");
        assert!(
            raw.contains("daemon.afk") && raw.contains("workers.afk"),
            "the sink must carry its source paths"
        );

        let stripped = kitchen_sink().stripped();
        let debug = format!("{stripped:?}");

        // Every `line:` field renders as `0`.
        assert_eq!(
            nonzero_lines(&debug),
            0,
            "a span survived stripping: {debug}"
        );
        // No source path survives (the `Sandbox.file` / `Code.file` spans).
        assert!(
            !debug.contains("daemon.afk") && !debug.contains("workers.afk"),
            "a source path survived stripping: {debug}"
        );
        // Semantic content is untouched: the sink still holds everything it loaded, the
        // pool `svc.0` included.
        assert_eq!(stripped.services.len(), 4);
        assert_eq!(stripped.agents[0].settings.scalar("model").unwrap(), "opus");
        let svc = service(&stripped, "svc.0");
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

    const ONE_SERVICE: &str = "import \"afkd\"\nimport \"svc:interval\"\n\na :: service(interval) {\n  every 1m\n\n  on_run proc(run: afkd.Run) {\n    $ echo x\n  }\n}\n";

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
        assert_eq!(svc.file, PathBuf::new());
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
        assert_eq!(agent.file, PathBuf::new());
        assert_eq!(agent.settings.entries()[0].line, 0);

        let wf = &cfg.workflows[0];
        assert_eq!(wf.line, 0);
        assert_eq!(
            (wf.code.line, wf.code.file.as_path()),
            (0, PathBuf::new().as_path())
        );

        assert_eq!(cfg.runs_dir.as_ref().unwrap().line, 0);
        assert_eq!(cfg.runs_dir.as_ref().unwrap().value, "/tmp/runs");
    }

    /// An agent **definition**'s skill order is not semantic (ADR-0017 §3): the same
    /// names in another order are the same agent. A *changed* list still is not.
    #[test]
    fn a_reordered_definition_skill_list_is_semantically_equal() {
        let agent = |skills: &str| {
            load_src(&format!(
                "import \"ai:claude\"\n\ncoder :: agent(claude) {{ skills [ {skills} ] }}\n"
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

    /// A service in the built-in jail `unconfined` (§8.3) names it, though no definition
    /// of it exists: it lowers to the name alone, with no sandbox in the config.
    #[test]
    fn a_service_in_the_built_in_jail_lowers_to_its_name() {
        let cfg = load_src(
            "import \"afkd\"\nimport \"svc:manual\"\n\nbuilt_in :: service(manual) {\n  jail unconfined\n\n  on_run proc(run: afkd.Run) {\n    jailed unconfined {\n      $ echo 日本\n    }\n  }\n}\n",
        );
        assert_eq!(
            service(&cfg, "built_in").sandbox.as_deref(),
            Some("unconfined")
        );
        assert_eq!(cfg.sandboxes, [] as [crate::model::Sandbox; 0]);
        let stripped = cfg.stripped();
        assert_eq!(
            service(&stripped, "built_in").sandbox.as_deref(),
            Some("unconfined")
        );
        assert_eq!(stripped.sandboxes, [] as [crate::model::Sandbox; 0]);
    }

    /// The exhaustiveness contract holds **by construction**. These two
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
