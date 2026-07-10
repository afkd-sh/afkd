//! The reload-staleness spec: **drift means semantic drift** (ADR-0028 amendment).
//!
//! `ctrl+r` marks a running service *stale* when its [`EffectiveDef`](super::EffectiveDef)
//! drifted, and the only cure for a stale service is a restart: `cleanup`, re-`init`,
//! a killed in-flight run, a re-armed trigger. So the marker must fire **exactly** when
//! that cost is justified. Both failure directions are bugs, and each is worse than a
//! missing feature:
//!
//! - a **false positive** (a comment marks the file's every service) destroys the
//!   signal — the only safe response becomes "restart everything", which is precisely
//!   the disruption the marker exists to avoid;
//! - a **false negative** (an edited sandbox policy marks nothing) silently changes a
//!   service's confinement at the next restart.
//!
//! 1. formatting-only edits MUST NOT drift;
//! 2. semantic edits inside the service block MUST drift;
//! 3. semantic edits to a *reached* dependency MUST drift;
//! 4. edits to an *unreached* dependency MUST NOT drift the subject (the closure is
//!    scoped, not global) — asserted from the other side of every Axis 3 fixture;
//! 5. the run-state cross product: `stale == changed ∩ running`, asserted by [`drift`]
//!    on every Axis 2/3/4 row, plus the orphan/adopt corners;
//! 6. property tests: for a generated config, *any* pair of formatting styles yields no
//!    drift, and any single semantic mutation drifts exactly the reaching set — the
//!    oracle computed from the generated graph, never from the code under test.
//!
//! Axis 7 (the end-to-end `reload_now` lock) lives beside the reload wiring in
//! [`crate::interactive`].

use std::collections::{HashMap, HashSet};

use afkd_config::{semantically_eq, Config, ConfigLoader, MemoryLoader};

use super::{reconcile, ConfigOfRecord};

// --- Fixtures and the one assertion helper ----------------------------------

fn load_src(src: &str) -> Config {
    load_files(&[("afkd.conf", src)])
}

/// Load a multi-file config; `files[0]` is the root.
fn load_files(files: &[(&str, &str)]) -> Config {
    let mut loader = MemoryLoader::new();
    for (name, src) in files {
        loader = loader.with(name, *src);
    }
    let root = files[0].0;
    ConfigLoader::builder()
        .loader(loader)
        .root(root)
        .load()
        .expect("fixture must be a valid config")
}

/// Reconcile `old` → `new` at **both** run-states and return the drifted service names,
/// sorted.
///
/// This is where Axis 5 is crossed with every other axis, without a test explosion. The
/// reconcile contract says `changed` is run-state-agnostic and `stale` is its running
/// subset; every fixture below runs through here, so every row asserts it:
///
/// - with every service of the old config running: `stale == changed`;
/// - with nothing running: `changed` unchanged, `stale` empty.
///
/// The running set is the *old* config's service names — the realistic one (only a
/// service that was in the last-good config can be running), and the one that keeps a
/// newly-added id out of the `adopted` corner.
fn drift_between(old: &Config, new: &Config) -> Vec<String> {
    let cor = ConfigOfRecord {
        config: old.clone(),
        recipes: HashMap::new(),
    };
    let all_running: HashSet<String> = old.services.iter().map(|s| s.name.clone()).collect();

    let hot = reconcile(&cor, new, &all_running);
    let cold = reconcile(&cor, new, &HashSet::new());

    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let (hot_changed, hot_stale) = (sorted(hot.changed), sorted(hot.stale));
    let cold_changed = sorted(cold.changed);

    assert!(
        hot.adopted.is_empty(),
        "fixture leaked into the adopted corner; use the dedicated adopt test"
    );
    assert_eq!(
        hot_changed, cold_changed,
        "`changed` must be run-state-agnostic"
    );
    assert_eq!(
        hot_stale, hot_changed,
        "`stale` must be exactly `changed ∩ running`"
    );
    assert!(cold.stale.is_empty(), "`stale` is running-only");
    hot_changed
}

fn drift(old_src: &str, new_src: &str) -> Vec<String> {
    drift_between(&load_src(old_src), &load_src(new_src))
}

/// Axis 1's assertion: the two sources differ textually, describe the **same config**
/// (so the reload's "Config unchanged" fast path fires), and drift nothing.
fn assert_formatting_only(old_src: &str, new_src: &str) {
    assert_ne!(old_src, new_src, "the fixture does not actually differ");
    let (old, new) = (load_src(old_src), load_src(new_src));
    assert!(
        semantically_eq(&old, &new),
        "a formatting-only edit changed the config's meaning"
    );
    assert_eq!(
        drift_between(&old, &new),
        Vec::<String>::new(),
        "a formatting-only edit marked a service stale"
    );
}

/// Axis 1's weaker assertion, for edits that *do* change the config (a service added,
/// removed, or reordered elsewhere in the file) but must not drift the **subject**.
fn assert_no_drift(old_src: &str, new_src: &str) {
    assert_eq!(
        drift(old_src, new_src),
        Vec::<String>::new(),
        "an edit elsewhere in the file drifted a service that does not reach it"
    );
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

// --- Axis 1: formatting-only edits MUST NOT drift ---------------------------

/// The subject of the Axis 1 rows: one service reaching a const, a sandbox (via the
/// service-level key), an agent, and a workflow — so every span-bearing construct in
/// its dependency closure is in play.
const A1: &str = r#"const MSG hello
sandbox strict { network none }
agent coder { timeout 1m; worker claude { model opus } }
workflow helper { run_agent coder }
service a {
  work_dir "/repo"
  trigger interval { every 1m }
  sandbox strict
  env { TOKEN "t" }
  run {
    run_workflow helper
    run_cmd "@{MSG}"
  }
}
"#;

#[test]
fn a_comment_above_the_file_drifts_nothing() {
    assert_formatting_only(A1, &format!("# a note about this config\n{A1}"));
}

#[test]
fn a_comment_removed_or_edited_drifts_nothing() {
    let with = format!("# before\n{A1}");
    let edited = format!("# after, saying something else entirely\n{A1}");
    assert_formatting_only(&with, A1);
    assert_formatting_only(&with, &edited);
}

#[test]
fn a_blank_line_anywhere_drifts_nothing() {
    // Above the subject, inside its block, and after it.
    assert_formatting_only(A1, &format!("\n\n{A1}"));
    assert_formatting_only(A1, &A1.replace("  run {", "\n  run {"));
    assert_formatting_only(A1, &format!("{A1}\n\n"));
}

#[test]
fn indentation_and_same_line_whitespace_drift_nothing() {
    let reindented = A1
        .replace("  work_dir", "        work_dir")
        .replace("  trigger", "\ttrigger")
        .replace(
            "sandbox strict { network none }",
            "sandbox strict {   network   none   }",
        );
    assert_formatting_only(A1, &reindented);
}

#[test]
fn a_statement_reflowed_across_lines_drifts_nothing() {
    // A block written on one line, then across several, and back.
    let reflowed = A1.replace(
        "agent coder { timeout 1m; worker claude { model opus } }",
        "agent coder {\n  timeout 1m\n  worker claude {\n    model opus\n  }\n}",
    );
    assert_formatting_only(A1, &reflowed);
    assert_formatting_only(&reflowed, A1);
}

#[test]
fn optional_semicolon_separators_drift_nothing() {
    let semis = A1.replace(
        "  run {\n    run_workflow helper\n    run_cmd \"@{MSG}\"\n  }",
        "  run { run_workflow helper; run_cmd \"@{MSG}\" }",
    );
    assert_formatting_only(A1, &semis);
}

#[test]
fn an_unrelated_service_added_removed_or_reordered_drifts_nothing() {
    // The subject reaches none of these, and they sit *above* it, so every line of its
    // own definition moves.
    let y = "service y { trigger none run { run_cmd \"y\" } }\n";
    let z = "service z { trigger none run { run_cmd \"z\" } }\n";
    let with_y = format!("{y}{A1}");
    let with_yz = format!("{y}{z}{A1}");
    let with_zy = format!("{z}{y}{A1}");

    assert_no_drift(A1, &with_y); // added
    assert_no_drift(&with_y, A1); // removed
    assert_no_drift(&with_yz, &with_zy); // reordered
}

#[test]
fn a_definition_moved_verbatim_into_an_include_drifts_nothing() {
    // The moved `sandbox` carries a `file` span (stamped at splice) and the moved
    // service's lines restart at 1 in the new file. Neither is a semantic change: the
    // service is confined by the same policy either way.
    let split_root = "const MSG hello\ninclude \"defs.conf\"\nagent coder { timeout 1m; worker claude { model opus } }\nworkflow helper { run_agent coder }\ninclude \"svc.conf\"\n";
    let split = load_files(&[
        ("afkd.conf", split_root),
        ("defs.conf", "sandbox strict { network none }\n"),
        (
            "svc.conf",
            "service a {\n  work_dir \"/repo\"\n  trigger interval { every 1m }\n  sandbox strict\n  env { TOKEN \"t\" }\n  run {\n    run_workflow helper\n    run_cmd \"@{MSG}\"\n  }\n}\n",
        ),
    ]);
    let single = load_src(A1);
    assert_ne!(single, split, "the derived Eq sees the moved spans");
    assert!(
        semantically_eq(&single, &split),
        "a definition moved into an include is the same definition"
    );
    assert_eq!(drift_between(&single, &split), Vec::<String>::new());
}

#[test]
fn a_definition_moved_within_its_file_drifts_nothing() {
    // Reorder the workflow / agent / sandbox / const definitions around the service.
    let shuffled = "workflow helper { run_agent coder }\nagent coder { timeout 1m; worker claude { model opus } }\nconst MSG hello\nsandbox strict { network none }\nservice a {\n  work_dir \"/repo\"\n  trigger interval { every 1m }\n  sandbox strict\n  env { TOKEN \"t\" }\n  run {\n    run_workflow helper\n    run_cmd \"@{MSG}\"\n  }\n}\n";
    // The definition *vectors* reorder, so the whole `Config` is not semantically equal
    // — but the subject's effective def resolves each dependency by name, so no drift.
    assert_no_drift(A1, shuffled);
}

#[test]
fn a_deprecated_key_alias_drifts_nothing() {
    // `root` and `on_trigger` lower to the same fields as `work_dir` and `run`.
    assert_formatting_only(A1, &A1.replace("work_dir \"/repo\"", "root \"/repo\""));
    assert_formatting_only(A1, &A1.replace("  run {", "  on_trigger {"));
}

#[test]
fn a_const_reference_versus_its_literal_drifts_nothing() {
    // `@CONST` substitutes textually at load, so both spellings load the same atoms.
    assert_formatting_only(A1, &A1.replace("run_cmd \"@{MSG}\"", "run_cmd \"hello\""));
    let literal_model = A1.replace("const MSG hello", "const MSG hello\nconst MODEL opus");
    assert_formatting_only(
        &literal_model,
        &literal_model.replace("model opus", "model @MODEL"),
    );
}

#[test]
fn an_implicit_default_written_out_explicitly_drifts_nothing() {
    // `autostart` defaults to `true`; writing it makes no difference.
    assert_formatting_only(
        A1,
        &A1.replace("  work_dir", "  autostart true\n  work_dir"),
    );
}

#[test]
fn a_typed_duration_respelled_drifts_nothing() {
    // `timeout` is parsed to a `Duration`, so `60s` and `1m` are the same value. (The
    // *opaque* trigger settings are the documented residual: see the module docs on
    // `EffectiveDef`.)
    assert_formatting_only(A1, &A1.replace("timeout 1m", "timeout 60s"));
}

// --- Axis 2: semantic edits inside the service block MUST drift -------------

/// The Axis 2 subject: a service block exercising every slot an edit can land in.
const A2: &str = r#"sandbox strict { network none }
sandbox loose { network host }
service a {
  work_dir "/repo"
  autostart true
  trigger interval { every 1m }
  sandbox strict
  env { TOKEN "t" }
  run {
    if is_file "/a" { run_cmd "x" }
    delete_file "/tmp/x" { force true }
    run_cmd "y"
  }
}
"#;

/// Every Axis 2 row: one edit inside the service block, one drifted service.
#[test]
fn every_semantic_edit_inside_the_service_block_drifts() {
    let rows: &[(&str, String)] = &[
        (
            "a step added",
            A2.replace("    run_cmd \"y\"", "    run_cmd \"y\"\n    run_cmd \"z\""),
        ),
        ("a step removed", A2.replace("    run_cmd \"y\"\n", "")),
        (
            "steps reordered",
            A2.replace(
                "    delete_file \"/tmp/x\" { force true }\n    run_cmd \"y\"",
                "    run_cmd \"y\"\n    delete_file \"/tmp/x\" { force true }",
            ),
        ),
        (
            "a guard expression changed",
            A2.replace("if is_file \"/a\"", "if not is_file \"/a\""),
        ),
        (
            "a prop-bag value changed",
            A2.replace("force true", "force false"),
        ),
        (
            "an env binding value changed",
            A2.replace("TOKEN \"t\"", "TOKEN \"u\""),
        ),
        (
            "work_dir changed",
            A2.replace("work_dir \"/repo\"", "work_dir \"/other\""),
        ),
        (
            "the trigger kind changed",
            A2.replace("trigger interval { every 1m }", "trigger none"),
        ),
        (
            "a trigger setting changed",
            A2.replace("every 1m", "every 5m"),
        ),
        (
            "the service-level sandbox name changed",
            A2.replace("  sandbox strict", "  sandbox loose"),
        ),
        (
            "autostart flipped",
            A2.replace("autostart true", "autostart false"),
        ),
    ];
    for (what, edited) in rows {
        assert_eq!(
            drift(A2, edited),
            names(&["a"]),
            "{what}: an edit inside the service block must drift it"
        );
    }
}

// --- Axes 3 + 4: reached dependencies drift, unreached ones do not ----------

/// The Axis 3/4 fixture: two services with **disjoint** dependency closures. Every row
/// edits one side and asserts the other is untouched, so each fixture proves Axis 3 (a
/// reached edit drifts) and Axis 4 (an unreached edit does not) at once.
const A3: &str = r#"const CA "alpha"
const CB "beta"
sandbox sa { network none }
sandbox sb { network host }
agent aa { worker claude { model opus } }
agent ab { worker claude { model sonnet } }
workflow wa { in_sandbox sa { run_agent aa } }
workflow wb { run_cmd "@{CB}" }
service reacher {
  trigger none
  run { run_workflow wa; run_cmd "@{CA}" }
}
service bystander {
  trigger none
  sandbox sb
  run { run_workflow wb; run_agent ab }
}
"#;

/// Assert `edit` drifts exactly `expected`, from the shared Axis 3/4 fixture.
fn a3(edit: &str, replacement: &str, expected: &[&str]) {
    assert!(A3.contains(edit), "fixture no longer contains `{edit}`");
    assert_eq!(
        drift(A3, &A3.replace(edit, replacement)),
        names(expected),
        "editing `{edit}` must drift exactly {expected:?}"
    );
}

#[test]
fn an_agent_edit_drifts_only_the_services_that_reach_it() {
    // Settings, the typed `timeout`, and the typed `skills` list are all agent content.
    a3(
        "agent aa { worker claude { model opus } }",
        "agent aa { worker claude { model haiku } }",
        &["reacher"],
    );
    a3(
        "agent aa { worker claude { model opus } }",
        "agent aa { timeout 5m; worker claude { model opus } }",
        &["reacher"],
    );
    a3(
        "agent aa { worker claude { model opus } }",
        "agent aa { worker claude { model opus; skills code/review } }",
        &["reacher"],
    );
    // The other side: `ab` is reached only by `bystander`.
    a3(
        "agent ab { worker claude { model sonnet } }",
        "agent ab { worker claude { model haiku } }",
        &["bystander"],
    );
}

#[test]
fn a_workflow_edit_drifts_only_the_services_that_reach_it() {
    a3(
        "workflow wa { in_sandbox sa { run_agent aa } }",
        "workflow wa { in_sandbox sa { run_agent aa; run_cmd \"more\" } }",
        &["reacher"],
    );
    a3(
        "workflow wb { run_cmd \"@{CB}\" }",
        "workflow wb { run_cmd \"changed\" }",
        &["bystander"],
    );
}

#[test]
fn a_sandbox_policy_edit_drifts_every_service_it_confines() {
    // `sa` is reached through an `in_sandbox` step nested in a reached workflow.
    a3(
        "sandbox sa { network none }",
        "sandbox sa { network loopback }",
        &["reacher"],
    );
    // `sb` is reached through the **service-level `sandbox` key** — the desugaring
    // happens in the app layer, so the loaded body holds no `in_sandbox` step to find.
    // This is the false negative the closure used to have: editing a policy silently
    // changed a service's confinement with no marker at all.
    a3(
        "sandbox sb { network host }",
        "sandbox sb { network none }",
        &["bystander"],
    );
}

#[test]
fn a_const_edit_drifts_only_the_services_whose_closure_consumes_it() {
    // `CA` is spliced into `reacher`'s own body; `CB` into a workflow only `bystander`
    // reaches.
    a3("const CA \"alpha\"", "const CA \"ALPHA\"", &["reacher"]);
    a3("const CB \"beta\"", "const CB \"BETA\"", &["bystander"]);
}

#[test]
fn a_const_reaching_only_an_agent_or_a_sandbox_policy_drifts_its_readers() {
    // The const is consumed *only* inside a reached agent's opaque settings…
    let src = "const M opus\nagent aa { worker claude { model @M } }\nagent ab { worker claude { model sonnet } }\nservice reacher { trigger none run { run_agent aa } }\nservice bystander { trigger none run { run_agent ab } }\n";
    assert_eq!(
        drift(src, &src.replace("const M opus", "const M haiku")),
        names(&["reacher"])
    );

    // …and only inside a reached sandbox policy.
    let src = "const NET none\nsandbox sa { network @NET }\nsandbox sb { network host }\nservice reacher { trigger none; sandbox sa; run { run_cmd \"x\" } }\nservice bystander { trigger none; sandbox sb; run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(src, &src.replace("const NET none", "const NET loopback")),
        names(&["reacher"])
    );
}

#[test]
fn a_nested_workflow_body_drifts_its_transitive_callers() {
    // Two levels deep: `outer` → `inner`. Only the service calling `outer` reaches it.
    let src = "workflow inner { run_cmd \"deep\" }\nworkflow outer { run_workflow inner }\nworkflow other { run_cmd \"o\" }\nservice reacher { trigger none run { run_workflow outer } }\nservice bystander { trigger none run { run_workflow other } }\n";
    assert_eq!(
        drift(src, &src.replace("run_cmd \"deep\"", "run_cmd \"deeper\"")),
        names(&["reacher"])
    );
}

#[test]
fn a_workflow_cycle_terminates_and_still_drifts() {
    // A self-referential workflow: the walk breaks the cycle, and an edit to the cyclic
    // body still drifts its caller (it does not silently drop out of the closure).
    let src = "workflow loop { run_cmd \"a\"; run_workflow loop }\nservice reacher { trigger none run { run_workflow loop } }\nservice bystander { trigger none run { run_cmd \"b\" } }\n";
    assert_eq!(
        drift(src, &src.replace("run_cmd \"a\"", "run_cmd \"A\"")),
        names(&["reacher"])
    );
    // Two workflows in a mutual cycle terminate too.
    let src = "workflow p { run_cmd \"p\"; run_workflow q }\nworkflow q { run_workflow p }\nservice reacher { trigger none run { run_workflow p } }\n";
    assert_eq!(
        drift(src, &src.replace("run_cmd \"p\"", "run_cmd \"P\"")),
        names(&["reacher"])
    );
}

// --- Axis 5: the run-state corners `drift` cannot reach ---------------------

#[test]
fn an_orphaned_id_is_neither_changed_nor_stale() {
    // A removed-but-running id is `orphaned`. It is not in the new config, so it has no
    // effective def to compare: it never lands in `changed`/`stale`.
    let old = ConfigOfRecord {
        config: load_src("service a { trigger none run { run_cmd \"x\" } }\nservice b { trigger none run { run_cmd \"y\" } }\n"),
        recipes: HashMap::new(),
    };
    let new = load_src("service a { trigger none run { run_cmd \"x\" } }\n");
    let r = reconcile(
        &old,
        &new,
        &["a", "b"].iter().map(|s| s.to_string()).collect(),
    );
    assert_eq!(r.orphaned, names(&["b"]));
    assert!(r.changed.is_empty() && r.stale.is_empty());
}

#[test]
fn an_adopted_id_is_stale_even_under_a_formatting_only_rewrite() {
    // Pinned residual (ADR-0028): an adopted id re-binds a running orphan whose old
    // definition the config-of-record no longer retains, so there is nothing to compare
    // against — it is stale unconditionally, span-blindness notwithstanding. A later
    // change that reconstructs the orphan's def has to change this test on purpose.
    let old = ConfigOfRecord {
        config: load_src("service a { trigger none run { run_cmd \"x\" } }\n"),
        recipes: HashMap::new(),
    };
    // `b` is running as an orphan; the reload re-adds it, byte-identical but for a comment.
    let new = load_src("service a { trigger none run { run_cmd \"x\" } }\n# a note\nservice b { trigger none run { run_cmd \"y\" } }\n");
    let r = reconcile(
        &old,
        &new,
        &["a", "b"].iter().map(|s| s.to_string()).collect(),
    );
    assert_eq!(r.adopted, names(&["b"]));
    assert_eq!(r.stale, names(&["b"]));
    assert_eq!(r.changed, names(&["b"]));
    // And `a` — a plain replaced id, pushed down two lines — is untouched.
    assert!(!r.stale.contains(&"a".to_string()));
}

// --- Documented residuals: the status quo, pinned ---------------------------
//
// Today's behaviour is locked below, so a later change that changes one has to change a
// test on purpose rather than by accident.

#[test]
fn an_opaque_setting_respelled_still_drifts() {
    // RESIDUAL (accepted): the core is vendor-blind, so a trigger's settings are opaque
    // scalars and their *spelling* is their identity. `every "60s"` and `every "1m"` are
    // the same cadence, but only the interval provider knows `every` is a duration — the
    // fix for this lives in the providers, not here.
    let src = "service a { trigger interval { every \"60s\" } run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(src, &src.replace("60s", "1m")),
        names(&["a"]),
        "an opaque scalar respelled is (still) drift"
    );

    // Not a residual, as it happens: `work_dir` is a typed `PathBuf`, which compares by
    // component, so a trailing slash is already invisible.
    let src = "service a { work_dir \"/repo\"; trigger none; run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(src, &src.replace("/repo", "/repo/")),
        Vec::<String>::new()
    );
}

#[test]
fn a_reordered_list_or_settings_block_still_drifts() {
    // RESIDUAL (accepted): no vec is canonicalized. `SettingsTree` entry order is
    // documented as *meaningful* (a lifecycle sequence), so it must drift; an agent's
    // `skills` order probably is not, but the same ordered `Vec<String>` backs it and
    // `variant_name` hashes it in order, so reordering is not free to make invisible.
    let src = "agent coder { worker claude { skills one two; model opus; effort high } }\nservice a { trigger none; run { run_agent coder } }\n";
    assert_eq!(
        drift(src, &src.replace("skills one two", "skills two one")),
        names(&["a"]),
        "a reordered skills list drifts"
    );
    assert_eq!(
        drift(
            src,
            &src.replace("model opus; effort high", "effort high; model opus")
        ),
        names(&["a"]),
        "a reordered settings block drifts (entry order is meaningful)"
    );
}

// --- Axis 6: the properties -------------------------------------------------
//
// The rows above are examples. These are the guarantee.
//
// Rather than mutating config *text* — which cannot safely toggle a `;` or reflow a
// block — the generator builds a small config **graph** and renders it twice, under two
// independently generated formatting styles. The oracle ("which services reach the
// mutated node?") is a plain walk over the generated edges, computed **without** calling
// `effective_def` or `collect_reachable_refs`: if the generator and the implementation
// ever disagree, one of them is wrong and the suite says so.

mod gen {
    //! A generated config graph, its two-style renderer, and the reachability oracle.

    use std::collections::HashSet;

    /// The `network` values a generated sandbox cycles through. Three, so a mutation
    /// always has somewhere else to go.
    const NETS: [&str; 3] = ["none", "loopback", "host"];

    /// A body text no generated step ever spells, so appending it is always an edit.
    pub const MARKER: &str = "mutation-marker";

    /// A step that names at most one shared resource.
    #[derive(Debug, Clone)]
    pub enum GenLeaf {
        /// `run_cmd "<text>[ @{Ck}]"` — the optional const reference is spliced in.
        Cmd {
            text: String,
            const_ref: Option<usize>,
        },
        /// `run_agent ag<i>`
        Agent(usize),
        /// `run_workflow wf<i>`
        Workflow(usize),
    }

    /// One step of a generated body: a bare leaf, a leaf under an `in_sandbox` scope, or
    /// a leaf under an `if`/`else` (so the guard and the else-arm are walked too).
    #[derive(Debug, Clone)]
    pub enum GenStep {
        Leaf(GenLeaf),
        Sandboxed(usize, GenLeaf),
        Guarded(GenLeaf),
    }

    #[derive(Debug, Clone)]
    pub struct GenSandbox {
        pub net: usize,
        pub const_ref: Option<usize>,
    }

    #[derive(Debug, Clone)]
    pub struct GenAgent {
        pub model: String,
        pub const_ref: Option<usize>,
    }

    #[derive(Debug, Clone)]
    pub struct GenService {
        /// The **service-level** `sandbox NAME` key — the dependency the closure used to
        /// miss, so the generator emits it beside the `in_sandbox` form.
        pub sandbox_key: Option<usize>,
        pub body: Vec<GenStep>,
    }

    #[derive(Debug, Clone)]
    pub struct GenConfig {
        pub consts: Vec<String>,
        pub sandboxes: Vec<GenSandbox>,
        pub agents: Vec<GenAgent>,
        pub workflows: Vec<Vec<GenStep>>,
        pub services: Vec<GenService>,
    }

    /// How a [`GenConfig`] is written out. Two styles of the same config differ only in
    /// whitespace, comments, separators, and block layout — never in meaning.
    #[derive(Debug, Clone)]
    pub struct Style {
        pub indent: usize,
        pub semicolons: bool,
        pub comments: bool,
        pub blank_lines: bool,
        pub inline_blocks: bool,
    }

    /// Clamp every generated index into range and force the workflow call graph to be
    /// acyclic (`wf<i>` may only call `wf<j>` with `j > i`), so the oracle's walk is a
    /// plain recursion and the generated config always loads.
    pub fn normalize(cfg: &mut GenConfig) {
        let (nc, ns, na, nw) = (
            cfg.consts.len(),
            cfg.sandboxes.len(),
            cfg.agents.len(),
            cfg.workflows.len(),
        );
        let cref = |r: &mut Option<usize>| {
            if let Some(k) = r {
                *k %= nc;
            }
        };
        for sb in &mut cfg.sandboxes {
            sb.net %= NETS.len();
            cref(&mut sb.const_ref);
        }
        for ag in &mut cfg.agents {
            cref(&mut ag.const_ref);
        }
        // `wf<i>` may call only strictly later workflows; a call that cannot be retargeted
        // (the last workflow) degrades to a plain command.
        for i in 0..nw {
            let mut body = std::mem::take(&mut cfg.workflows[i]);
            if body.is_empty() {
                body.push(GenStep::Leaf(GenLeaf::Cmd {
                    text: "base".into(),
                    const_ref: None,
                }));
            }
            for step in &mut body {
                fix_step(step, nc, ns, na, nw, Some(i));
            }
            cfg.workflows[i] = body;
        }
        for svc in &mut cfg.services {
            if let Some(sb) = &mut svc.sandbox_key {
                *sb %= ns;
            }
            if svc.body.is_empty() {
                svc.body.push(GenStep::Leaf(GenLeaf::Cmd {
                    text: "base".into(),
                    const_ref: None,
                }));
            }
            for step in &mut svc.body {
                fix_step(step, nc, ns, na, nw, None);
            }
        }
    }

    /// `within` is `Some(i)` inside `wf<i>`'s body (a call must target `j > i`), and
    /// `None` inside a service body (any workflow is callable).
    fn fix_step(
        step: &mut GenStep,
        nc: usize,
        ns: usize,
        na: usize,
        nw: usize,
        within: Option<usize>,
    ) {
        match step {
            GenStep::Leaf(l) | GenStep::Guarded(l) => fix_leaf(l, nc, na, nw, within),
            GenStep::Sandboxed(sb, l) => {
                *sb %= ns;
                fix_leaf(l, nc, na, nw, within);
            }
        }
    }

    fn fix_leaf(leaf: &mut GenLeaf, nc: usize, na: usize, nw: usize, within: Option<usize>) {
        match leaf {
            GenLeaf::Cmd { text: _, const_ref } => {
                if let Some(k) = const_ref {
                    *k %= nc;
                }
            }
            GenLeaf::Agent(a) => *a %= na,
            GenLeaf::Workflow(j) => match within {
                // Inside `wf<i>`: retarget to a strictly later workflow, or degrade to a
                // plain command when `wf<i>` is the last one — the call graph stays acyclic.
                Some(i) if i + 1 < nw => *j = i + 1 + (*j % (nw - i - 1)),
                Some(_) => {
                    *leaf = GenLeaf::Cmd {
                        text: "leaf".into(),
                        const_ref: None,
                    }
                }
                None => *j %= nw,
            },
        }
    }

    // --- Rendering ----------------------------------------------------------

    /// A rendered statement: a leaf line, a `header { body }` block, or an `if`/`else`.
    enum Stmt {
        Leaf(String),
        Block(String, Vec<Stmt>),
        IfElse(String, Vec<Stmt>, Vec<Stmt>),
    }

    impl Stmt {
        /// Whether the statement ends in a `}` — a terminator, so no `;` may follow it.
        fn brace_terminated(&self) -> bool {
            !matches!(self, Stmt::Leaf(_))
        }
    }

    fn emit(stmt: &Stmt, st: &Style, depth: usize, out: &mut String) {
        let pad = " ".repeat(st.indent * depth);
        match stmt {
            Stmt::Leaf(text) => {
                if !st.inline_blocks {
                    out.push_str(&pad);
                }
                out.push_str(text);
            }
            Stmt::Block(header, body) => {
                emit_open(header, st, &pad, out);
                emit_body(body, st, depth, out);
                emit_close(st, &pad, out);
            }
            Stmt::IfElse(header, body, else_body) => {
                emit_open(header, st, &pad, out);
                emit_body(body, st, depth, out);
                emit_close(st, &pad, out);
                out.push_str(" else {");
                emit_body(else_body, st, depth, out);
                emit_close(st, &pad, out);
            }
        }
    }

    fn emit_open(header: &str, st: &Style, pad: &str, out: &mut String) {
        if !st.inline_blocks {
            out.push_str(pad);
        }
        out.push_str(header);
        out.push_str(" {");
    }

    fn emit_close(st: &Style, pad: &str, out: &mut String) {
        if st.inline_blocks {
            out.push_str(" }");
        } else {
            out.push('\n');
            out.push_str(pad);
            out.push('}');
        }
    }

    fn emit_body(body: &[Stmt], st: &Style, depth: usize, out: &mut String) {
        for (i, stmt) in body.iter().enumerate() {
            // A `}`-terminated statement is its own separator; a value-terminated one
            // needs a newline or a `;`.
            let needs_semi = i > 0 && !body[i - 1].brace_terminated();
            if st.inline_blocks {
                out.push_str(if needs_semi { "; " } else { " " });
            } else {
                out.push_str(if needs_semi && st.semicolons {
                    ";\n"
                } else {
                    "\n"
                });
            }
            emit(stmt, st, depth + 1, out);
        }
    }

    fn leaf_stmt(leaf: &GenLeaf) -> Stmt {
        Stmt::Leaf(match leaf {
            GenLeaf::Cmd { text, const_ref } => match const_ref {
                Some(k) => format!("run_cmd \"{text} @{{C{k}}}\""),
                None => format!("run_cmd \"{text}\""),
            },
            GenLeaf::Agent(a) => format!("run_agent ag{a}"),
            GenLeaf::Workflow(w) => format!("run_workflow wf{w}"),
        })
    }

    fn step_stmt(step: &GenStep) -> Stmt {
        match step {
            GenStep::Leaf(l) => leaf_stmt(l),
            GenStep::Sandboxed(sb, l) => {
                Stmt::Block(format!("in_sandbox sb{sb}"), vec![leaf_stmt(l)])
            }
            GenStep::Guarded(l) => Stmt::IfElse(
                "if is_file \"/g\"".into(),
                vec![leaf_stmt(l)],
                vec![Stmt::Leaf("run_cmd \"else\"".into())],
            ),
        }
    }

    /// Write `cfg` out in the given `style`. Definition order is fixed, so two styles of
    /// the same config describe the same [`Config`](afkd_config::Config) exactly.
    pub fn render(cfg: &GenConfig, st: &Style) -> String {
        let mut defs: Vec<Stmt> = Vec::new();

        for (i, value) in cfg.consts.iter().enumerate() {
            defs.push(Stmt::Leaf(format!("const C{i} \"{value}\"")));
        }
        for (i, sb) in cfg.sandboxes.iter().enumerate() {
            let mut body = vec![Stmt::Leaf(format!("network {}", NETS[sb.net]))];
            if let Some(k) = sb.const_ref {
                body.push(Stmt::Leaf(format!("read_only \"/ro/@{{C{k}}}\"")));
            }
            defs.push(Stmt::Block(format!("sandbox sb{i}"), body));
        }
        for (i, ag) in cfg.agents.iter().enumerate() {
            let model = match ag.const_ref {
                Some(k) => format!("@{{C{k}}}"),
                None => ag.model.clone(),
            };
            defs.push(Stmt::Block(
                format!("agent ag{i}"),
                vec![Stmt::Block(
                    "worker claude".into(),
                    vec![Stmt::Leaf(format!("model \"{model}\""))],
                )],
            ));
        }
        for (i, steps) in cfg.workflows.iter().enumerate() {
            defs.push(Stmt::Block(
                format!("workflow wf{i}"),
                steps.iter().map(step_stmt).collect(),
            ));
        }
        for (i, svc) in cfg.services.iter().enumerate() {
            let mut body = vec![Stmt::Block(
                "trigger interval".into(),
                vec![Stmt::Leaf("every 1m".into())],
            )];
            if let Some(sb) = svc.sandbox_key {
                body.push(Stmt::Leaf(format!("sandbox sb{sb}")));
            }
            body.push(Stmt::Block(
                "run".into(),
                svc.body.iter().map(step_stmt).collect(),
            ));
            defs.push(Stmt::Block(format!("service sv{i}"), body));
        }

        let mut out = String::new();
        for def in &defs {
            if st.comments {
                out.push_str("# a note\n");
            }
            if st.blank_lines {
                out.push('\n');
            }
            emit(def, st, 0, &mut out);
            out.push('\n');
        }
        out
    }

    // --- The oracle ---------------------------------------------------------

    /// Everything a service reaches, walked over the **generated** edges — never over
    /// the loaded model, and never through the code under test.
    #[derive(Default)]
    pub struct Reach {
        pub agents: HashSet<usize>,
        pub workflows: HashSet<usize>,
        pub sandboxes: HashSet<usize>,
        pub consts: HashSet<usize>,
    }

    pub fn reach_of(cfg: &GenConfig, si: usize) -> Reach {
        let mut r = Reach::default();
        if let Some(sb) = cfg.services[si].sandbox_key {
            add_sandbox(cfg, sb, &mut r);
        }
        for step in &cfg.services[si].body {
            walk_step(cfg, step, &mut r);
        }
        r
    }

    fn add_sandbox(cfg: &GenConfig, sb: usize, r: &mut Reach) {
        if r.sandboxes.insert(sb) {
            if let Some(k) = cfg.sandboxes[sb].const_ref {
                r.consts.insert(k);
            }
        }
    }

    fn walk_step(cfg: &GenConfig, step: &GenStep, r: &mut Reach) {
        match step {
            GenStep::Leaf(l) | GenStep::Guarded(l) => walk_leaf(cfg, l, r),
            GenStep::Sandboxed(sb, l) => {
                add_sandbox(cfg, *sb, r);
                walk_leaf(cfg, l, r);
            }
        }
    }

    fn walk_leaf(cfg: &GenConfig, leaf: &GenLeaf, r: &mut Reach) {
        match leaf {
            GenLeaf::Cmd { text: _, const_ref } => {
                if let Some(k) = const_ref {
                    r.consts.insert(*k);
                }
            }
            GenLeaf::Agent(a) => {
                if r.agents.insert(*a) {
                    if let Some(k) = cfg.agents[*a].const_ref {
                        r.consts.insert(k);
                    }
                }
            }
            GenLeaf::Workflow(w) => {
                if r.workflows.insert(*w) {
                    for step in &cfg.workflows[*w] {
                        walk_step(cfg, step, r);
                    }
                }
            }
        }
    }

    // --- Mutations ----------------------------------------------------------

    /// One semantic edit to exactly one node of the graph.
    #[derive(Debug, Clone)]
    pub enum Mutation {
        ServiceBody(usize),
        AgentSetting(usize),
        WorkflowBody(usize),
        SandboxPolicy(usize),
        ConstValue(usize),
    }

    impl Mutation {
        /// Clamp the generated index into range for `cfg`.
        pub fn normalize(&mut self, cfg: &GenConfig) {
            match self {
                Mutation::ServiceBody(i) => *i %= cfg.services.len(),
                Mutation::AgentSetting(i) => *i %= cfg.agents.len(),
                Mutation::WorkflowBody(i) => *i %= cfg.workflows.len(),
                Mutation::SandboxPolicy(i) => *i %= cfg.sandboxes.len(),
                Mutation::ConstValue(i) => *i %= cfg.consts.len(),
            }
        }

        /// Apply the edit, returning the mutated graph. Every arm is guaranteed to change
        /// the node (a distinct `network`, a marker command, a suffixed value).
        pub fn apply(&self, cfg: &GenConfig) -> GenConfig {
            let mut out = cfg.clone();
            let marker = GenStep::Leaf(GenLeaf::Cmd {
                text: MARKER.into(),
                const_ref: None,
            });
            match *self {
                Mutation::ServiceBody(i) => out.services[i].body.push(marker),
                Mutation::WorkflowBody(i) => out.workflows[i].push(marker),
                Mutation::AgentSetting(i) => {
                    out.agents[i].const_ref = None;
                    out.agents[i].model = MARKER.into();
                }
                Mutation::SandboxPolicy(i) => {
                    out.sandboxes[i].net = (cfg.sandboxes[i].net + 1) % NETS.len()
                }
                Mutation::ConstValue(i) => out.consts[i].push('z'),
            }
            out
        }

        /// The services this edit must drift, from the generated graph alone: the ones
        /// whose closure contains the mutated node.
        pub fn expect(&self, cfg: &GenConfig) -> Vec<String> {
            let hits = |pred: &dyn Fn(&Reach) -> bool| -> Vec<String> {
                (0..cfg.services.len())
                    .filter(|&si| pred(&reach_of(cfg, si)))
                    .map(|si| format!("sv{si}"))
                    .collect()
            };
            match *self {
                Mutation::ServiceBody(i) => vec![format!("sv{i}")],
                Mutation::AgentSetting(i) => hits(&|r| r.agents.contains(&i)),
                Mutation::WorkflowBody(i) => hits(&|r| r.workflows.contains(&i)),
                Mutation::SandboxPolicy(i) => hits(&|r| r.sandboxes.contains(&i)),
                Mutation::ConstValue(i) => hits(&|r| r.consts.contains(&i)),
            }
        }
    }
}

mod props {
    //! The proptest strategies over [`super::gen`], and the two properties P1/P2.

    use proptest::prelude::*;

    use super::gen::{
        normalize, render, GenAgent, GenConfig, GenLeaf, GenSandbox, GenService, GenStep, Mutation,
        Style,
    };
    use super::{drift_between, load_src};
    use afkd_config::semantically_eq;

    /// A short lowercase word: a command's text, an agent's model. Deliberately never
    /// [`super::gen::MARKER`], so a mutation is always a real edit.
    fn word() -> impl Strategy<Value = String> {
        "[a-z]{1,5}".prop_map(|s| s)
    }

    /// Indices are generated loosely and clamped by `normalize`, so the strategies stay
    /// independent of the collection sizes drawn alongside them.
    const IDX: std::ops::Range<usize> = 0..4;

    fn arb_leaf() -> impl Strategy<Value = GenLeaf> {
        prop_oneof![
            (word(), proptest::option::of(IDX))
                .prop_map(|(text, const_ref)| GenLeaf::Cmd { text, const_ref }),
            IDX.prop_map(GenLeaf::Agent),
            IDX.prop_map(GenLeaf::Workflow),
        ]
    }

    fn arb_step() -> impl Strategy<Value = GenStep> {
        prop_oneof![
            arb_leaf().prop_map(GenStep::Leaf),
            (IDX, arb_leaf()).prop_map(|(sb, l)| GenStep::Sandboxed(sb, l)),
            arb_leaf().prop_map(GenStep::Guarded),
        ]
    }

    fn arb_body() -> impl Strategy<Value = Vec<GenStep>> {
        prop::collection::vec(arb_step(), 1..4)
    }

    fn arb_config() -> impl Strategy<Value = GenConfig> {
        (
            prop::collection::vec(word(), 1..4),
            prop::collection::vec(
                (0usize..3, proptest::option::of(IDX))
                    .prop_map(|(net, const_ref)| GenSandbox { net, const_ref }),
                1..4,
            ),
            prop::collection::vec(
                (word(), proptest::option::of(IDX))
                    .prop_map(|(model, const_ref)| GenAgent { model, const_ref }),
                1..4,
            ),
            prop::collection::vec(arb_body(), 1..4),
            prop::collection::vec(
                (proptest::option::of(IDX), arb_body())
                    .prop_map(|(sandbox_key, body)| GenService { sandbox_key, body }),
                1..4,
            ),
        )
            .prop_map(|(consts, sandboxes, agents, workflows, services)| {
                let mut cfg = GenConfig {
                    consts,
                    sandboxes,
                    agents,
                    workflows,
                    services,
                };
                normalize(&mut cfg);
                cfg
            })
    }

    fn arb_style() -> impl Strategy<Value = Style> {
        (
            0usize..4,
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(indent, semicolons, comments, blank_lines, inline_blocks)| Style {
                    indent,
                    semicolons,
                    comments,
                    blank_lines,
                    inline_blocks,
                },
            )
    }

    fn arb_mutation() -> impl Strategy<Value = Mutation> {
        prop_oneof![
            IDX.prop_map(Mutation::ServiceBody),
            IDX.prop_map(Mutation::AgentSetting),
            IDX.prop_map(Mutation::WorkflowBody),
            IDX.prop_map(Mutation::SandboxPolicy),
            IDX.prop_map(Mutation::ConstValue),
        ]
    }

    /// The generator is the largest new surface here, and a renderer bug would make both
    /// properties pass vacuously (or fail for the wrong reason). Pin it deterministically:
    /// a config using **every** construct the generator can emit must load under **every**
    /// one of the 64 style combinations (4 indents × 4 independent flags), and all 64 must
    /// describe the same config.
    #[test]
    fn every_style_combination_renders_the_same_loadable_config() {
        let mut cfg = GenConfig {
            consts: vec!["alpha".into(), "beta".into()],
            sandboxes: vec![
                GenSandbox {
                    net: 0,
                    const_ref: Some(0),
                },
                GenSandbox {
                    net: 2,
                    const_ref: None,
                },
            ],
            agents: vec![
                GenAgent {
                    model: "opus".into(),
                    const_ref: None,
                },
                GenAgent {
                    model: "unused".into(),
                    const_ref: Some(1),
                },
            ],
            workflows: vec![
                vec![
                    GenStep::Leaf(GenLeaf::Workflow(1)),
                    GenStep::Sandboxed(0, GenLeaf::Agent(0)),
                ],
                vec![GenStep::Guarded(GenLeaf::Cmd {
                    text: "deep".into(),
                    const_ref: Some(0),
                })],
            ],
            services: vec![
                GenService {
                    sandbox_key: Some(1),
                    body: vec![GenStep::Leaf(GenLeaf::Workflow(0))],
                },
                GenService {
                    sandbox_key: None,
                    body: vec![
                        GenStep::Guarded(GenLeaf::Agent(1)),
                        GenStep::Sandboxed(
                            1,
                            GenLeaf::Cmd {
                                text: "x".into(),
                                const_ref: Some(1),
                            },
                        ),
                    ],
                },
            ],
        };
        normalize(&mut cfg);

        let styles: Vec<Style> = (0..64)
            .map(|bits: usize| Style {
                indent: bits & 0b11,
                semicolons: bits & 0b000_100 != 0,
                comments: bits & 0b001_000 != 0,
                blank_lines: bits & 0b010_000 != 0,
                inline_blocks: bits & 0b100_000 != 0,
            })
            .collect();

        let first = load_src(&render(&cfg, &styles[0]));
        for style in &styles {
            let src = render(&cfg, style);
            let loaded = load_src(&src);
            assert!(
                semantically_eq(&first, &loaded),
                "style {style:?} rendered a different config:\n{src}"
            );
        }
        // And the fixture really does exercise the generator: two services, one confined
        // by the service-level key, reaching a two-level workflow chain.
        assert_eq!(first.services.len(), 2);
        assert_eq!(first.services[0].sandbox.as_deref(), Some("sb1"));
        assert_eq!(super::gen::reach_of(&cfg, 0).workflows.len(), 2);
    }

    /// The config both properties run under. Hoisted out of the `#![proptest_config(…)]`
    /// attribute so the tests below assert on the very expression `proptest!` evaluates,
    /// and cannot drift from it.
    fn proptest_config() -> ProptestConfig {
        ProptestConfig {
            cases: crate::DEFAULT_PROPTEST_CASES,
            max_shrink_iters: 2000,
            ..ProptestConfig::default()
        }
    }

    /// A shrunk counterexample is the whole value of a failure here — the raised case
    /// count buys nothing if the shrinker gives up before it reaches a readable config.
    #[test]
    fn shrink_budget_survives_the_raised_case_count() {
        assert_eq!(proptest_config().max_shrink_iters, 2000);
    }

    /// The properties draw [`crate::DEFAULT_PROPTEST_CASES`] by default, and `PROPTEST_CASES`
    /// beats that literal. The override is what lets the deep-fuzz CI job run this matrix at
    /// a high case count without a source edit, and it is a property of `proptest!`'s
    /// expansion — it passes the config expression through `contextualize_config`, which
    /// applies the environment *last* — so nothing here implements it. This test is the
    /// guard that it keeps holding.
    ///
    /// The environment cannot be mutated in-process to prove it: libtest runs tests on
    /// threads and each property reads the environment as it starts, so a `set_var` would
    /// race the properties running alongside. Instead the test re-executes its own binary,
    /// once per case, and reads back the count the child would run with.
    #[test]
    fn case_count_defaults_to_the_policy_and_honours_the_environment() {
        const PROBE: &str = "AFKD_PROPTEST_CASES_PROBE";

        // Child branch: report the count `proptest!` would use, and nothing else.
        if std::env::var_os(PROBE).is_some() {
            println!(
                "cases={}",
                proptest::test_runner::contextualize_config(proptest_config()).cases
            );
            return;
        }

        // libtest addresses this test by `module_path!()` minus the crate segment, so a
        // rename of the module cannot silently stop matching (the child would run zero
        // tests, print no `cases=` line, and the probe below would panic).
        let this = format!(
            "{}::case_count_defaults_to_the_policy_and_honours_the_environment",
            module_path!().split_once("::").unwrap().1
        );

        let probe = |cases: Option<&str>| -> String {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", &this, "--nocapture"]).env(PROBE, "1");
            match cases {
                Some(n) => cmd.env("PROPTEST_CASES", n),
                // The deep CI job runs this binary with `PROPTEST_CASES` set, so the
                // default half only means anything if the child cannot see it.
                None => cmd.env_remove("PROPTEST_CASES"),
            };
            let out = cmd.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(out.status.success(), "probe child failed:\n{stdout}");
            stdout
                .lines()
                .find_map(|l| l.strip_prefix("cases=").map(str::to_owned))
                .unwrap_or_else(|| panic!("child printed no `cases=` line:\n{stdout}"))
        };

        assert_eq!(probe(None), crate::DEFAULT_PROPTEST_CASES.to_string());
        assert_eq!(probe(Some("7")), "7");
    }

    proptest! {
        #![proptest_config(proptest_config())]

        /// **P1 — a formatting-only rewrite is not a change.** For any generated config
        /// and any two styles, the two renderings load to semantically equal configs and
        /// reconcile to an empty `changed` and an empty `stale`.
        #[test]
        fn formatting_only_rewrites_never_drift(cfg in arb_config(), s1 in arb_style(), s2 in arb_style()) {
            let old = load_src(&render(&cfg, &s1));
            let new = load_src(&render(&cfg, &s2));
            prop_assert!(semantically_eq(&old, &new), "two styles of one config must mean the same thing");
            prop_assert!(drift_between(&old, &new).is_empty(), "a restyled config drifted a service");
        }

        /// **P2 — one semantic mutation drifts exactly the reaching set.** The two sides
        /// are rendered under *different* styles, so a formatting false positive cannot
        /// hide inside a true positive: `changed` must equal the oracle's reaching set,
        /// no more and no less. The `SandboxPolicy` arm covers both the `in_sandbox` and
        /// the service-level `sandbox` route to a policy.
        #[test]
        fn one_mutation_drifts_exactly_the_reaching_set(
            cfg in arb_config(),
            s1 in arb_style(),
            s2 in arb_style(),
            mut mutation in arb_mutation(),
        ) {
            mutation.normalize(&cfg);
            let mutated = mutation.apply(&cfg);
            let old = load_src(&render(&cfg, &s1));
            let new = load_src(&render(&mutated, &s2));

            let mut expected = mutation.expect(&cfg);
            expected.sort();
            // `drift_between` also asserts `stale == changed ∩ running` on both run states.
            prop_assert_eq!(drift_between(&old, &new), expected, "mutation: {:?}", mutation);
        }
    }
}
