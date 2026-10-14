//! The reload-staleness spec: **drift means semantic drift** (ADR-0028 amendment).
//!
//! `ctrl+r` marks a running service *stale* when its [`EffectiveDef`](super::EffectiveDef)
//! drifted, and the only cure for a stale service is a restart: `cleanup`, re-`init`,
//! a killed in-flight run, a re-armed trigger. So the marker must run **exactly** when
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
//!    on every Axis 2/3/4 row, plus the orphan/adopt corners — where a service that left
//!    the config and came back is compared against the def stashed when it was orphaned,
//!    so a verbatim re-add drifts nothing ([`an_adopted_id_readded_verbatim_is_neither_changed_nor_stale`])
//!    — with `autostart` the one documented exception, since it is initial-state-only and
//!    no running instance ever reads it: `changed`, never `stale`
//!    ([`autostart_is_changed_but_never_stale`], and its adopt-path mirror);
//! 6. property tests: for a generated config, *any* pair of formatting styles means the
//!    same thing and yields no drift (P1a); *any* reordering of its definitions yields no
//!    drift either, though it is a different `Config` (P1b); any single semantic mutation
//!    drifts exactly the reaching set (P2); and a re-adopted orphan drifts by exactly the
//!    same oracle as a replaced service (P3) — each oracle computed from the generated
//!    graph, never from the code under test.
//!
//! Axis 7 (the end-to-end reload lock) lives with the reload wiring in the headless run
//! loop (`headless_reload`), exercised end-to-end by the `cli` crate's `e2e_headless`
//! suite (a wire/SIGHUP reload applied on the run path).

use std::collections::HashSet;
use std::sync::Arc;

use afkd_config::{semantically_eq, variant_name, AgentOverride, Config, Step};
use afkd_lang::ir;

use super::{effective_def, ConfigOfRecord, OrphanStash, Reconcile};
use crate::factories::BuiltinSchema;
use crate::testconfig::reload_src;
use crate::testconfig::v1::{load_files, load_src};

// --- Fixtures and the one assertion helper ----------------------------------

/// [`super::reconcile`] under the **production** schema — the `BuiltinSchema` the reload
/// wiring passes, which declares each provider's duration keys. The whole matrix reconciles
/// through this shim, so a row stays about drift rather than about the declaration seam; the
/// two tests that are *about* the seam call `super::reconcile` with their own schema.
fn reconcile(old: &ConfigOfRecord, new: &Config, running: &HashSet<String>) -> Reconcile {
    super::reconcile(old, new, running, &BuiltinSchema)
}

/// [`super::behaves_the_same`] under the production schema — the reload's "Config unchanged"
/// notion, which canonicalizes provider-declared durations. The matrix asserts equality
/// through this rather than the narrower [`semantically_eq`], because the `duration_millis`
/// style axis rewrites an opaque trigger scalar that is span-equal only after canonicalization.
fn behaves_the_same(a: &Config, b: &Config) -> bool {
    super::behaves_the_same(a, b, &BuiltinSchema)
}

/// The realistic running set: the *old* config's service names — only a service that was
/// in the last-good config can be running, and this keeps a newly-added id out of the
/// `adopted` corner.
fn all_running(old: &Config) -> HashSet<String> {
    old.services.iter().map(|s| s.name.clone()).collect()
}

/// Reconcile `old` → `new` at **one** run state and return `(changed, stale)`, both sorted.
///
/// The primitive the whole matrix is built from. It carries the two things no fixture may
/// break, whatever the run state: the adopted corner stays empty (it has its own tests),
/// and `stale ⊆ changed` — the containment the autostart-blind projection preserves by
/// construction, asserted here on every row and every property case anyway.
fn drift_at(old: &Config, new: &Config, running: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    let cor = ConfigOfRecord {
        config: old.clone(),
        ..Default::default()
    };
    let result = reconcile(&cor, new, running);

    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let (changed, stale) = (sorted(result.changed), sorted(result.stale));

    assert!(
        result.adopted.is_empty(),
        "fixture leaked into the adopted corner; use the dedicated adopt test"
    );
    assert!(
        stale.iter().all(|name| changed.contains(name)),
        "`stale` must be a subset of `changed`: {stale:?} ⊄ {changed:?}"
    );
    (changed, stale)
}

/// Reconcile `old` → `new` at **both** run states and return `(changed, stale)` — the
/// latter as seen with everything running.
///
/// This is where Axis 5 is crossed with every other axis, without a test explosion. The
/// reconcile contract says `changed` is run-state-agnostic and `stale` is running-only;
/// every fixture below runs through here, so every row asserts both.
fn drift_sets(old: &Config, new: &Config) -> (Vec<String>, Vec<String>) {
    let (hot_changed, hot_stale) = drift_at(old, new, &all_running(old));
    let (cold_changed, cold_stale) = drift_at(old, new, &HashSet::new());

    assert_eq!(
        hot_changed, cold_changed,
        "`changed` must be run-state-agnostic"
    );
    assert!(cold_stale.is_empty(), "`stale` is running-only");
    (hot_changed, hot_stale)
}

/// [`drift_sets`] plus the equality that holds for every semantic edit **but `autostart`**:
/// a running service whose definition drifted is stale. Returns the drifted names, sorted.
///
/// The carve-out is [`autostart_is_changed_but_never_stale`]'s; every other row goes
/// through here, so the exception cannot silently widen to a second field.
fn drift_between(old: &Config, new: &Config) -> Vec<String> {
    let (changed, stale) = drift_sets(old, new);
    assert_eq!(
        stale, changed,
        "`stale` must be exactly `changed ∩ running`"
    );
    changed
}

fn drift(old_src: &str, new_src: &str) -> Vec<String> {
    drift_between(&load_src(old_src), &load_src(new_src))
}

/// Axis 1's assertion: the two sources differ textually, describe the **same config**
/// (the behavioural half of the reload's "Config unchanged" fast path), and drift nothing.
/// Only the half: the fast path also requires an empty wire-metadata diff, and the
/// `duration_millis` axis is exactly where the two come apart — it preserves meaning and
/// changes the rendered cadence cell, so that reload is applied rather than short-circuited.
fn assert_formatting_only(old_src: &str, new_src: &str) {
    assert_ne!(old_src, new_src, "the fixture does not actually differ");
    let (old, new) = (load_src(old_src), load_src(new_src));
    assert!(
        behaves_the_same(&old, &new),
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
    // service is confined by the same policy either way. Since ADR-0072 removed the `group`
    // key and the `.conf`-basename default, a service's bucket is its namespace (part of the
    // name), so moving it between files leaves its group untouched — the move drifts nothing.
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
    // Interleave the workflow / agent / const / sandbox definitions around the service.
    // `Config` holds one vector per kind and A1 has one definition of each, so moving a
    // workflow past an agent permutes **nothing**: this is a formatting-only edit, and the
    // subject's effective def resolves each dependency by name anyway.
    let shuffled = "workflow helper { run_agent coder }\nagent coder { timeout 1m; worker claude { model opus } }\nconst MSG hello\nsandbox strict { network none }\nservice a {\n  work_dir \"/repo\"\n  trigger interval { every 1m }\n  sandbox strict\n  env { TOKEN \"t\" }\n  run {\n    run_workflow helper\n    run_cmd \"@{MSG}\"\n  }\n}\n";
    assert_formatting_only(A1, shuffled);
}

#[test]
fn two_definitions_of_one_kind_swapped_drift_nothing() {
    // The other half, and the reason P1 is two properties (`props::reordered_definitions_never_drift`):
    // swapping two definitions of the **same** kind does permute a `Config` vector, so the
    // two configs are not semantically equal — and still no service drifts, because a
    // dependency is reached by name, not by position.
    let two = A1.replace(
        "sandbox strict { network none }",
        "sandbox strict { network none }\nsandbox other { network host }",
    );
    let swapped = two.replace(
        "sandbox strict { network none }\nsandbox other { network host }",
        "sandbox other { network host }\nsandbox strict { network none }",
    );
    let (before, after) = (load_src(&two), load_src(&swapped));
    assert!(
        !semantically_eq(&before, &after),
        "the definition vectors must really permute, or this is an Axis 1 row"
    );
    assert_no_drift(&two, &swapped);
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

#[test]
fn a_reordered_env_block_drifts_nothing() {
    // Env binding order is not semantic: distinct keys resolve through a name-keyed
    // `BTreeMap` and a duplicate key is a load-time fault, so a running service sees the
    // same environment however the bindings were ordered. `StripSpans` sorts both the
    // service-level `env` and a body-level `in_env` before the reload compares them — so a
    // reorder of either is a formatting-only edit. (`E<k>` stays paired with its value; only
    // the textual order swaps.)
    let svc = |env: &str, in_env: &str| {
        format!(
            "service a {{\n  trigger none\n  env {{ {env} }}\n  run {{ in_env {{ {in_env} }} {{ run_cmd \"x\" }} }}\n}}\n"
        )
    };
    let base = svc("A \"1\"; B \"2\"", "C \"3\"; D \"4\"");
    assert_formatting_only(&base, &svc("B \"2\"; A \"1\"", "C \"3\"; D \"4\"")); // service-level
    assert_formatting_only(&base, &svc("A \"1\"; B \"2\"", "D \"4\"; C \"3\"")); // in_env
    assert_formatting_only(&base, &svc("B \"2\"; A \"1\"", "D \"4\"; C \"3\"")); // both

    // Sorted, not ignored: a changed value on either block still drifts the service.
    assert_eq!(
        drift(&base, &svc("A \"1\"; B \"9\"", "C \"3\"; D \"4\"")),
        names(&["a"]),
        "a changed service-level env value drifts"
    );
    assert_eq!(
        drift(&base, &svc("A \"1\"; B \"2\"", "C \"3\"; D \"9\"")),
        names(&["a"]),
        "a changed in_env value drifts"
    );
}

/// The subject of the skills rows: one service reaching `coder` through a retuning
/// call-site override, so *both* skill lists the model carries — `Agent.skills` and
/// `AgentOverride.skills` — are in the service's closure and each can be moved alone.
fn skills_src(definition: &str, call_site: &str) -> String {
    format!(
        "agent coder {{ worker claude {{ skills {definition}; model opus; effort high }} }}\n\
         service a {{\n  trigger none\n  run {{ run_agent coder {{ worker {{ skills {call_site} }} }} }}\n}}\n"
    )
}

#[test]
fn a_reordered_skills_list_never_drifts() {
    // Skill order is not semantic (ADR-0017 §3): resolve → link → grant is
    // order-independent and shadowing is by search-root precedence, not list position.
    // `StripSpans` sorts the list before the reload compares it, so a resorted list is a
    // formatting-only edit — the definition's list and the override's alike.
    let src = skills_src("one two", "one two");
    assert_formatting_only(&src, &skills_src("two one", "one two"));
    assert_formatting_only(&src, &skills_src("one two", "two one"));
    assert_formatting_only(&src, &skills_src("two one", "two one"));

    // Sorted, not ignored: a skill added or dropped is a real change to a reached agent.
    assert_eq!(
        drift(&src, &skills_src("one two three", "one two")),
        names(&["a"]),
        "a skill added to the definition drifts"
    );
    assert_eq!(
        drift(&src, &skills_src("one two", "one")),
        names(&["a"]),
        "a skill dropped from the override drifts"
    );
}

#[test]
fn drift_and_variant_name_agree_on_the_skills_axis() {
    // **Acceptance: the two notions of "the same agent" agree.** `reconcile` compares
    // span-stripped `EffectiveDef`s; the variant registry mints a name by hashing the
    // override. Step 7/8 sorts `skills` on both sides, and sorting only one would split
    // the notion in two — the reload reporting no change while a different agent is
    // registered. So the biconditional is asserted, not the two halves separately.
    //
    // **The table's rows are load-bearing, and the claim holds only on the skills axis.**
    // The biconditional is *false* for overrides in general: `prompt` survives stripping
    // (so it drifts) but is deliberately never hashed by `variant_name` — it rides the
    // step, not the agent — so two prompt-only calls are drift-with-the-same-name. The
    // table stays sound because it carries exactly **one** non-retuning row: every pair
    // that row forms differs on both sides (base name vs `coder#…`), while every other
    // pair differs only in its skills. A second non-retuning row (a bare `run_agent
    // coder`, a second prompt) would make this test red through no fault of the code.
    let over_src = |over: &str| {
        format!(
            "agent coder {{ worker claude {{ skills a b; model opus }} }}\nservice s {{ trigger none; run {{ run_agent coder{over} }} }}\n"
        )
    };
    // The `AgentOverride` the loaded service's single `run_agent` step carries: both
    // notions read the *same* parsed override, so no hand-built one can drift from the DSL.
    let over_of = |cfg: &Config| -> AgentOverride {
        let Step::RunAgent { over, .. } = &cfg.services[0].on_trigger[0] else {
            panic!("the fixture's only step is a `run_agent`");
        };
        over.clone()
    };

    let overrides = [
        " { prompt \"go\" }",
        " { worker { skills a } }",
        " { worker { skills a b } }",
        " { worker { skills b a } }",
        " { worker { skills a b c } }",
        " { worker { skills a c b } }",
        " { worker { skills b a c } }",
        " { worker { skills b c a } }",
        " { worker { skills c a b } }",
        " { worker { skills c b a } }",
    ];
    let loaded: Vec<Config> = overrides.iter().map(|o| load_src(&over_src(o))).collect();

    let (mut agreed_same, mut agreed_different) = (0usize, 0usize);
    for (i, a) in loaded.iter().enumerate() {
        for (j, b) in loaded.iter().enumerate() {
            let no_drift = drift_between(a, b).is_empty();
            let same_name =
                variant_name("coder", &over_of(a)) == variant_name("coder", &over_of(b));
            assert_eq!(
                no_drift, same_name,
                "`{}` vs `{}`: no drift is {no_drift}, same variant_name is {same_name}",
                overrides[i], overrides[j]
            );
            if i != j {
                *(if no_drift {
                    &mut agreed_same
                } else {
                    &mut agreed_different
                }) += 1;
            }
        }
    }
    // Non-vacuity: the matrix holds both answers off the diagonal. Its equivalence classes
    // are the prompt-only row, `[a]`, the two permutations of `[a, b]`, and the six of
    // `[a, b, c]`; a class of size `n` contributes `n * (n - 1)` agreeing ordered pairs,
    // and every pair across two classes is a real change.
    let ordered_pairs_within: usize = [1usize, 1, 2, 6].iter().map(|n| n * (n - 1)).sum();
    assert_eq!(
        agreed_same, ordered_pairs_within,
        "the permutation rows must agree"
    );
    assert!(agreed_different > 0, "the changed rows must disagree");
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
    ];
    for (what, edited) in rows {
        assert_eq!(
            drift(A2, edited),
            names(&["a"]),
            "{what}: an edit inside the service block must drift it"
        );
    }
}

/// The Axis 2 carve-out (ADR-0028 amendment): `autostart` is the one field of the service
/// block whose edit is `changed` but never `stale`, so it cannot ride the table above —
/// the table's contract *is* [`drift_between`]'s `stale == changed` equality.
///
/// `changed` and `stale` answer different questions. `autostart` decides whether a service
/// is armed at boot and is never read again, so flipping it on a **running** instance
/// changes nothing a restart could deliver. It is still a real definition edit: on a
/// **stopped** service it changes what the next boot does, and either way the reload
/// summary counts it.
#[test]
fn autostart_is_changed_but_never_stale() {
    let old = load_src(A2);
    let new = load_src(&A2.replace("autostart true", "autostart false"));

    let (changed, stale) = drift_at(&old, &new, &all_running(&old));
    assert_eq!(
        changed,
        names(&["a"]),
        "a running service's autostart flip is a definition edit"
    );
    assert!(
        stale.is_empty(),
        "a running instance never reads `autostart`; restarting it would accomplish nothing"
    );

    let (changed, stale) = drift_at(&old, &new, &HashSet::new());
    assert_eq!(
        changed,
        names(&["a"]),
        "a stopped service's autostart flip still changes what its next boot does"
    );
    assert!(stale.is_empty(), "`stale` is running-only");
}

/// The `afkd_queue` fixture (ADR-0052 §11): a declared lane, a **lane-mate** that never
/// mentions the step, and the controller whose body gains it. The lane-mate is what makes
/// "the step drifts nothing else" a live question rather than a vacuous one — a lane is
/// shared, so a naive implementation that treated the operand as a reachable definition
/// would restage every service on the lane.
const A2_LANE: &str = r#"queue heavy { parallelism 2 }
service ci {
  queue heavy
  trigger interval { every 1m }
  run { run_cmd "cargo test" }
}
service release {
  trigger none
  run {
    run_cmd "./swap.sh"
  }
}
"#;

#[test]
fn an_afkd_queue_step_drifts_exactly_as_an_afkd_reload_step_does() {
    // `afkd_queue` is **daemon
    // control, not semantics**, so a body gaining or losing it must drift precisely the
    // set a body gaining or losing `afkd_reload` drifts — no more, and in particular no
    // other service, not even a lane-mate. Both edits go through the same fixture and the
    // same `drift_sets`, so the two cannot be told apart by construction.
    let base = load_src(A2_LANE);
    let with = |step: &str| {
        load_src(&A2_LANE.replace("    run_cmd \"./swap.sh\"", &format!("    {step}")))
    };
    let queue_step = drift_sets(&base, &with("afkd_queue heavy { parallelism 1 }"));
    let reload_step = drift_sets(&base, &with("afkd_reload"));
    assert_eq!(
        queue_step, reload_step,
        "the lane-width step must drift exactly what `afkd_reload` drifts"
    );
    // …and what that shared answer *is*: the body's own service, and it alone.
    assert_eq!(queue_step.0, names(&["release"]));
    assert!(
        !queue_step.0.contains(&"ci".to_string()),
        "a lane-mate that never names the step must not be restaged: {:?}",
        queue_step.0
    );

    // The width is span-*kept*, for the reason `Queue::parallelism` is: an edit that only
    // changes the step's number is a real edit, so a reload cannot swallow it on the
    // "Config unchanged" fast path — and it still drifts nobody but its own service.
    let narrow = with("afkd_queue heavy { parallelism 1 }");
    let wide = with("afkd_queue heavy { parallelism 3 }");
    assert!(
        !behaves_the_same(&narrow, &wide),
        "a stripped width would make `change the number and reload` a silent no-op"
    );
    assert_eq!(drift_between(&narrow, &wide), names(&["release"]));
}

// --- Axis 2 (process-global): `runs_dir` drifts EVERY service ---------------

/// The process-global fixture: two services whose dependency closures are **disjoint** —
/// `ops::api` reaches the agent and nothing else, `ops::sweeper` the sandbox and nothing
/// else — so "every service drifted" is distinguishable from "the service that reaches the
/// edited node", which is what every other Axis 2/3 row asserts.
///
/// The base is written through a `const`, the way an operator writes one (`runs_dir` is
/// const-substituted at load, exactly like a `work_dir`), so the rows below edit a
/// *substituted* value rather than a literal the loader hands straight through.
const A2G: &str = r#"const ROOT "/srv/afkd"
runs_dir "@{ROOT}/runs"
sandbox strict { network none }
agent coder { timeout 1m; worker claude { model opus } }
service ops::api {
  work_dir "/srv/api"
  trigger interval { every "1m..3m" }
  run { run_agent coder }
}
service ops::sweeper {
  work_dir "/srv/sweeper"
  trigger interval { every 45s }
  run { in_sandbox strict { run_cmd "restic -r /srv/backups forget --keep-daily 7" } }
}
"#;

const A2G_SERVICES: [&str; 2] = ["ops::api", "ops::sweeper"];

/// Relocating the run base drifts **every** service, whatever it
/// reaches — the base is not reached *from* anywhere, it is where every service's run tree
/// is written on its next run (ADR-0028 amendment).
///
/// Through [`drift`], so `stale == changed` is asserted for free: the base is read on every
/// run, not once at boot, so it takes the `persist_runs` shape and not `autostart`'s.
/// [`drift_sets`] crosses it with both run states underneath.
#[test]
fn a_runs_dir_edit_drifts_every_service() {
    let rows: &[(&str, String)] = &[
        (
            "a relocated base",
            A2G.replace(r#"runs_dir "@{ROOT}/runs""#, r#"runs_dir "/mnt/nvme/runs""#),
        ),
        (
            "a base that only moved a level down",
            A2G.replace(
                r#"runs_dir "@{ROOT}/runs""#,
                r#"runs_dir "@{ROOT}/runs/live""#,
            ),
        ),
        (
            "the same const, resolving elsewhere",
            A2G.replace(r#"const ROOT "/srv/afkd""#, r#"const ROOT "/srv/afkd2""#),
        ),
    ];
    for (what, edited) in rows {
        assert_eq!(
            drift(A2G, edited),
            names(&A2G_SERVICES),
            "{what}: a `runs_dir` edit must drift every service, not only a reacher"
        );
    }
}

/// The two edges a plain value-compare gets wrong: the directive **appearing** (the daemon
/// was on its default `<state dir>/runs` base and is now pinned) and **disappearing** (it
/// falls back to that default). Both relocate every service's run tree, so both drift
/// everything.
#[test]
fn adding_or_removing_the_runs_dir_directive_drifts_every_service() {
    let without = A2G.replace("runs_dir \"@{ROOT}/runs\"\n", "");
    assert_eq!(
        drift(&without, A2G),
        names(&A2G_SERVICES),
        "`None → Some`: pinning the base relocates every service's run tree"
    );
    assert_eq!(
        drift(A2G, &without),
        names(&A2G_SERVICES),
        "`Some → None`: dropping the directive falls back to the default base, equally"
    );
}

/// Axis 1 for the new member: the process-global compares span-blind like the other four,
/// so a directive that merely moved down a line is not drift. The guard against the false
/// positive this whole matrix exists to prevent — and, since the field drifts *every*
/// service, the one that would be loudest.
#[test]
fn a_runs_dir_directive_that_only_moved_drifts_nothing() {
    assert_formatting_only(
        A2G,
        &A2G.replace(
            "runs_dir \"@{ROOT}/runs\"",
            "# the central run corpus, on the fast disk\nruns_dir  \"@{ROOT}/runs\" ;",
        ),
    );
}

/// A reload that touches neither the base nor the block behaves exactly as it did
/// before the process-global joined the effective def — an ordinary service-body edit
/// drifts its own service and no other, with a `runs_dir` directive present throughout.
#[test]
fn an_unrelated_edit_leaves_runs_dir_out_of_it() {
    assert_eq!(
        drift(A2G, &A2G.replace("--keep-daily 7", "--keep-daily 30")),
        names(&["ops::sweeper"]),
        "the process-global must not widen an ordinary edit's blast radius"
    );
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

#[test]
fn a_dep_reached_only_through_init_drifts_its_service() {
    // `effective_def` walks all three lifecycle bodies — `init`, `on_trigger`, `cleanup` —
    // not just `run`. A workflow a service names **only** in its `init` (which runs at boot,
    // so it shapes the confinement/recipe the service comes up with) is in that service's
    // closure: editing it drifts exactly that service, and the twin it does not reach stays
    // put (the A3 disjoint-closure shape, moved onto `init`).
    let src = "workflow wi { run_cmd \"boot\" }\nworkflow wr { run_cmd \"other\" }\n\
        service reacher { trigger none; init { run_workflow wi } run { run_cmd \"x\" } }\n\
        service bystander { trigger none; run { run_workflow wr } }\n";
    assert_eq!(
        drift(src, &src.replace("run_cmd \"boot\"", "run_cmd \"BOOT\"")),
        names(&["reacher"]),
        "editing an init-reached workflow drifts its service"
    );
    // Axis 4: the workflow the init does not reach drifts only its own caller.
    assert_eq!(
        drift(src, &src.replace("run_cmd \"other\"", "run_cmd \"OTHER\"")),
        names(&["bystander"]),
    );
}

#[test]
fn a_dep_reached_only_through_cleanup_drifts_its_service() {
    // The same for `cleanup`, which runs at drain: a workflow named only there is still in
    // the service's closure, so editing it drifts exactly that service.
    let src = "workflow wc { run_cmd \"drain\" }\nworkflow wr { run_cmd \"other\" }\n\
        service reacher { trigger none; run { run_cmd \"x\" } cleanup { run_workflow wc } }\n\
        service bystander { trigger none; run { run_workflow wr } }\n";
    assert_eq!(
        drift(src, &src.replace("run_cmd \"drain\"", "run_cmd \"DRAIN\"")),
        names(&["reacher"]),
        "editing a cleanup-reached workflow drifts its service"
    );
    assert_eq!(
        drift(src, &src.replace("run_cmd \"other\"", "run_cmd \"OTHER\"")),
        names(&["bystander"]),
    );
}

// --- Axes 3 + 4 on v2: code reaches agents, sandboxes and procs -------------

/// The v2 Axis 3/4 fixture: the [`A3`] shape in v2, where a service reaches its agents,
/// sandboxes and procs only through its code. `reacher` reaches `aa` and `sa` through
/// the proc `wa`, `al` through a local and `ap` as an argument to `ask`; `bystander`
/// reaches `sb` by its `sandbox` key, `ab` by a send and `wb` by a call; nothing reaches
/// `au`.
const A3_V2: &str = r#"import "core"; import "core:manual"; import "vendor:claude"

sa :: sandbox { network none }
sb :: sandbox { network host }

aa :: agent(claude) { timeout 1h; model "opus" }
ab :: agent(claude) { model "sonnet" }
al :: agent(claude) { model "sonnet" }
ap :: agent(claude) { model "sonnet" }
au :: agent(claude) { model "sonnet" }

wa :: proc() {
  with sandbox(sa) {
    _ = aa <- "review the diff — 日本語のコメントも"
  }
}

wb :: proc() {
  $ echo b
}

ask :: proc(a: claude.Agent) {
  _ = a <- "plan the next step"
}

reacher :: service(manual) {
  on_run(run: core.Run) {
    wa()
    l := al
    _ = l <- "summarise\nthe thread"
    ask(ap)
  }
}

bystander :: service(manual) {
  sandbox sb
  on_run(run: core.Run) {
    wb()
    _ = ab <- "triage"
  }
}
"#;

/// [`drift_between`] over the v2 programs `old` and `new`, loaded from one dir as a
/// reload reads them.
fn drift_v2(old: &str, new: &str) -> Vec<String> {
    let (old, new) = reload_src(old, new);
    drift_between(&old, &new)
}

/// Assert `edit` drifts exactly `expected`, from the shared v2 Axis 3/4 fixture.
fn a3_v2(edit: &str, replacement: &str, expected: &[&str]) {
    assert!(A3_V2.contains(edit), "fixture no longer contains `{edit}`");
    assert_eq!(
        drift_v2(A3_V2, &A3_V2.replace(edit, replacement)),
        names(expected),
        "editing `{edit}` must drift exactly {expected:?}"
    );
}

#[test]
fn a_v2_agent_edit_drifts_only_the_services_whose_code_reaches_it() {
    // The live miss: `aa` is reached only through the proc `wa`, and its timeout doubled.
    a3_v2(
        "aa :: agent(claude) { timeout 1h; model \"opus\" }",
        "aa :: agent(claude) { timeout 2h; model \"opus\" }",
        &["reacher"],
    );
    a3_v2(
        "aa :: agent(claude) { timeout 1h; model \"opus\" }",
        "aa :: agent(claude) { timeout 1h; model \"haiku\" }",
        &["reacher"],
    );
    // The other side: `ab` is sent to by `bystander`'s own slot.
    a3_v2(
        "ab :: agent(claude) { model \"sonnet\" }",
        "ab :: agent(claude) { model \"haiku\" }",
        &["bystander"],
    );
}

#[test]
fn a_v2_agent_held_in_a_local_or_passed_as_an_argument_drifts_its_service() {
    a3_v2(
        "al :: agent(claude) { model \"sonnet\" }",
        "al :: agent(claude) { model \"haiku\" }",
        &["reacher"],
    );
    a3_v2(
        "ap :: agent(claude) { model \"sonnet\" }",
        "ap :: agent(claude) { model \"haiku\" }",
        &["reacher"],
    );
}

#[test]
fn a_v2_sandbox_edit_drifts_the_services_that_enter_it() {
    // `sa` is entered by a `with sandbox` inside a called proc.
    a3_v2(
        "sa :: sandbox { network none }",
        "sa :: sandbox { network loopback }",
        &["reacher"],
    );
    a3_v2(
        "sb :: sandbox { network host }",
        "sb :: sandbox { network none }",
        &["bystander"],
    );
}

#[test]
fn a_v2_proc_edit_drifts_the_services_that_call_it() {
    a3_v2(
        "    _ = aa <- \"review the diff — 日本語のコメントも\"\n",
        "    _ = aa <- \"review the diff — 日本語のコメントも\"\n    $ echo more\n",
        &["reacher"],
    );
    a3_v2("  $ echo b\n", "  $ echo changed\n", &["bystander"]);
    a3_v2(
        "  _ = a <- \"plan the next step\"\n",
        "  _ = a <- \"plan the next two steps\"\n",
        &["reacher"],
    );
}

#[test]
fn a_v2_proc_cycle_terminates_and_still_drifts() {
    // The checker refuses every recursive call, through a proc value too, so no loaded
    // program holds a cycle: splice `q → p` and `q → q` into the IR by hand, as a guard
    // against the walk ever recursing forever.
    let src = r#"import "core"; import "core:manual"; import "vendor:claude"

c :: agent(claude) { model "opus" }

p :: proc() {
  _ = c <- "x"
  q()
}

q :: proc() {
  $ echo q
}

reacher :: service(manual) {
  on_run(run: core.Run) {
    p()
  }
}
"#;
    let splice = |config: &mut Config| {
        let q = config
            .workflows
            .iter_mut()
            .find(|w| w.name == "q")
            .expect("q lowers to a workflow");
        let [Step::Code { code }] = q.steps.as_mut_slice() else {
            panic!("a proc lowers to one code step");
        };
        for callee in ["p", "q"] {
            Arc::make_mut(code).body.stmts.push(ir::Stmt {
                kind: ir::StmtKind::Expr(ir::Expr::Call {
                    callee: ir::Callee::Proc(callee.to_string()),
                    args: Vec::new(),
                }),
                line: 0,
            });
        }
    };
    let edited = src.replace("model \"opus\"", "model \"haiku\"");
    let (mut old, mut new) = reload_src(src, &edited);
    splice(&mut old);
    splice(&mut new);

    let def = effective_def(&old, &old.services[0]);
    let workflows: Vec<&str> = def.workflows.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(workflows, ["p", "q"], "each proc once, the cycle broken");
    let agents: Vec<&str> = def.agents.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(agents, ["c"]);
    assert_eq!(drift_between(&old, &new), names(&["reacher"]));
}

#[test]
fn a_v2_proc_value_or_instance_slot_drifts_its_service() {
    // A proc held in a constant, called through a loop variable.
    let src = r#"import "core"; import "core:manual"; import "vendor:claude"

g :: agent(claude) { model "opus" }
o :: agent(claude) { model "opus" }

groom :: proc() {
  _ = g <- "groom"
}

HOOKS :: [ groom ]

nightly :: service(manual) {
  on_run(run: core.Run) {
    for hook in HOOKS {
      hook()
    }
  }
}

other :: service(manual) {
  on_run(run: core.Run) {
    _ = o <- "x"
  }
}
"#;
    assert_eq!(
        drift_v2(
            src,
            &src.replace(
                "g :: agent(claude) { model \"opus\" }",
                "g :: agent(claude) { model \"haiku\" }"
            )
        ),
        names(&["nightly"])
    );

    // A schema instance's slot, called through the instance.
    let src = r#"import "core"; import "core:manual"; import "vendor:claude"

s :: agent(claude) { model "opus" }
o :: agent(claude) { model "opus" }

Target :: schema {
  host:    string,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"
  on_done() {
    _ = s <- "groom the deploy of #{staging.host} — 日本"
  }
}

deployer :: service(manual) {
  on_run(run: core.Run) {
    staging.on_done()
  }
}

other :: service(manual) {
  on_run(run: core.Run) {
    _ = o <- "x"
  }
}
"#;
    assert_eq!(
        drift_v2(
            src,
            &src.replace(
                "s :: agent(claude) { model \"opus\" }",
                "s :: agent(claude) { model \"haiku\" }"
            )
        ),
        names(&["deployer"])
    );
}

#[test]
fn an_edit_to_an_agent_no_v2_service_reaches_drifts_nothing() {
    a3_v2(
        "au :: agent(claude) { model \"sonnet\" }",
        "au :: agent(claude) { model \"haiku\" }",
        &[],
    );
    // The control: the same edit to a reached agent drifts its service.
    a3_v2(
        "ab :: agent(claude) { model \"sonnet\" }",
        "ab :: agent(claude) { model \"haiku\" }",
        &["bystander"],
    );
}

#[test]
fn a_comment_or_layout_edit_to_a_reached_v2_definition_drifts_nothing() {
    let edited = A3_V2
        .replace(
            "  with sandbox(sa) {\n",
            "  // confine the review to the repo\n\n  with sandbox(sa) {\n",
        )
        .replace(
            "aa :: agent(claude) { timeout 1h; model \"opus\" }",
            "// the reviewer, at most an hour a turn\naa :: agent(claude) {\n  timeout 1h\n\n  model   \"opus\"\n}\n",
        );
    assert_ne!(A3_V2, edited, "the fixture does not actually differ");
    let (old, new) = reload_src(A3_V2, &edited);
    assert!(
        behaves_the_same(&old, &new),
        "a comment or layout edit changed the config's meaning"
    );
    assert_eq!(
        drift_between(&old, &new),
        Vec::<String>::new(),
        "a comment or layout edit marked a service stale"
    );
    // The control: a real edit to the same agent drifts its service.
    a3_v2(
        "aa :: agent(claude) { timeout 1h; model \"opus\" }",
        "aa :: agent(claude) { timeout 2h; model \"opus\" }",
        &["reacher"],
    );
}

// --- Axis 5: the run-state corners `drift` cannot reach ---------------------

/// The Axis-5 subject: `a` stays put, `b` is the id that leaves and (usually) comes back.
const AB: &str =
    "service a { trigger none run { run_cmd \"x\" } }\nservice b { trigger none run { run_cmd \"y\" } }\n";
/// `AB` with `b` removed — the config a reload orphans `b` with.
const ONLY_A: &str = "service a { trigger none run { run_cmd \"x\" } }\n";

#[test]
fn an_orphaned_id_is_neither_changed_nor_stale() {
    // A removed-but-running id is `orphaned`. It is not in the new config, so it has no
    // effective def to compare: it never lands in `changed`/`stale`. Its old def is
    // stashed instead, so the reload that brings it back has a baseline to compare with.
    let old = ConfigOfRecord {
        config: load_src(AB),
        ..Default::default()
    };
    let new = load_src(ONLY_A);
    let r = reconcile(&old, &new, &running(&["a", "b"]));
    assert_eq!(r.orphaned, names(&["b"]));
    assert!(r.changed.is_empty() && r.stale.is_empty());
    let b = old.config.services.iter().find(|s| s.name == "b").unwrap();
    assert_eq!(
        r.orphan_defs.get("b"),
        Some(&effective_def(&old.config, b)),
        "the orphan's def is stashed, as computed against the config it is leaving"
    );
}

/// The running set for an Axis-5 row.
fn running(names: &[&str]) -> HashSet<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

/// Orphan `b` out of `old` and then reload `new`, both with `a` and `b` running: the two
/// reconciles a cut-and-paste of a service block really performs. Returns the second one.
///
/// The orphan's stashed def is produced by the **first** reconcile, never hand-planted, so
/// the rows below exercise the same stash the reload wiring carries.
fn orphan_then_readd(old: &str, new: &str) -> Reconcile {
    let cor = ConfigOfRecord {
        config: load_src(old),
        ..Default::default()
    };
    let orphaning = reconcile(&cor, &load_src(ONLY_A), &running(&["a", "b"]));
    assert_eq!(orphaning.orphaned, names(&["b"]), "the fixture orphans `b`");

    let cor = ConfigOfRecord {
        config: load_src(ONLY_A),
        orphan_defs: Arc::new(OrphanStash::new(orphaning.orphan_defs)),
    };
    let r = reconcile(&cor, &load_src(new), &running(&["a", "b"]));
    assert_eq!(r.adopted, names(&["b"]), "the fixture re-adopts `b`");
    assert!(
        r.orphan_defs.is_empty(),
        "adopting the orphan drops its stashed def"
    );
    // And `a` — a plain replaced id, pushed around the file — is never dragged along.
    assert!(!r.changed.contains(&"a".to_string()));
    assert!(!r.stale.contains(&"a".to_string()));
    r
}

#[test]
fn an_adopted_id_readded_verbatim_is_neither_changed_nor_stale() {
    // The re-adopt is a *comparison* against the stashed def, not a presumption: a service
    // block cut and pasted back — here landing under a fresh comment, two lines down — has
    // drifted nothing, so it earns neither `changed` nor `stale`.
    let r = orphan_then_readd(
        AB,
        "service a { trigger none run { run_cmd \"x\" } }\n# a note\nservice b { trigger none run { run_cmd \"y\" } }\n",
    );
    assert!(
        r.changed.is_empty() && r.stale.is_empty(),
        "a verbatim re-add drifted: changed={:?} stale={:?}",
        r.changed,
        r.stale
    );
}

#[test]
fn an_adopted_id_readded_with_an_edit_is_changed_and_stale() {
    // It came back different: the running instance predates the edit, exactly as on the
    // replaced path — `changed` because the definition differs, `stale` because the live
    // instance would behave differently.
    let r = orphan_then_readd(AB, &AB.replace("run_cmd \"y\"", "run_cmd \"EDITED\""));
    assert_eq!(r.changed, names(&["b"]));
    assert_eq!(r.stale, names(&["b"]));
}

#[test]
fn an_adopted_id_readded_with_only_an_autostart_flip_is_changed_but_never_stale() {
    // The `autostart` carve-out projects onto the adopt path unchanged: it is part of the
    // effective def (`changed`) but initial-state-only, and the adopted instance is already
    // running — restarting it would accomplish nothing (ADR-0028 amendment).
    let r = orphan_then_readd(
        AB,
        "service a { trigger none run { run_cmd \"x\" } }\nservice b { autostart false; trigger none run { run_cmd \"y\" } }\n",
    );
    assert_eq!(r.changed, names(&["b"]));
    assert!(r.stale.is_empty(), "an autostart flip is never stale");
}

#[test]
fn an_adopted_id_with_no_stashed_def_is_conservatively_stale() {
    // The fail-safe fallback: with no baseline to compare against — an orphan the current
    // cor never stashed, which the reload wiring cannot produce but a future control that
    // re-adopts a stopped orphan could — the running instance is presumed to predate the
    // returning definition. A false positive costs a restart; a false negative silently
    // runs an instance against an edited sandbox policy.
    let old = ConfigOfRecord {
        config: load_src(ONLY_A),
        ..Default::default()
    };
    let r = reconcile(&old, &load_src(AB), &running(&["a", "b"]));
    assert_eq!(r.adopted, names(&["b"]));
    assert_eq!(r.changed, names(&["b"]));
    assert_eq!(r.stale, names(&["b"]));
}

// --- Typed and declared values compare by value, not by spelling ------------
//
// The reload canonicalizes provider-**declared** duration keys and span-strips the typed
// core fields before comparing, so a value written two ways is not drift. What the core is
// *not* told is a duration keeps its spelling as its identity — the regression lock against
// guessing a scalar's type from its shape (ADR-0028 amendment).

#[test]
fn a_declared_duration_key_respelled_does_not_drift() {
    // `every "60s"` and `every "1m"` are the same cadence, so
    // the reload — which canonicalizes `interval`'s declared `every` — drifts nothing. A
    // *different* cadence still does: canonicalization collapses spellings, never values.
    let interval = "service a { trigger interval { every \"60s\" } run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(interval, &interval.replace("60s", "1m")),
        Vec::<String>::new(),
        "a declared duration respelled is not drift"
    );
    assert_eq!(
        drift(interval, &interval.replace("60s", "90s")),
        names(&["a"]),
        "a different cadence is still drift"
    );

    // Not `interval`-only: `fswatch` declares `debounce`, so the seam bites there too. `1s`
    // and `1000ms` are the same window.
    let watch =
        "service a { trigger fswatch { paths \".\"; debounce 1s } run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(watch, &watch.replace("debounce 1s", "debounce 1000ms")),
        Vec::<String>::new(),
        "a declared `fswatch` duration respelled is not drift"
    );
}

#[test]
fn an_undeclared_key_that_looks_like_a_duration_still_drifts() {
    // The lock against the type-guessing shortcut. Against a real
    // `trigger fswatch { … }` under the real `BuiltinSchema`, `debounce` (declared) is
    // canonicalized, but `glob` (a **file pattern** that happens to read as a duration) is
    // not. A file literally named `1m` is not the file named `60s`.
    let src = "service a { trigger fswatch { paths \".\"; debounce \"60s\"; glob \"1m\" } run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(src, &src.replace("debounce \"60s\"", "debounce \"1m\"")),
        Vec::<String>::new(),
        "a declared duration respelled is not drift"
    );
    assert_eq!(
        drift(src, &src.replace("glob \"1m\"", "glob \"60s\"")),
        names(&["a"]),
        "an undeclared pattern that looks like a duration is still drift"
    );
}

#[test]
fn a_typed_path_respelled_does_not_drift() {
    // A typed core field was never spelling-sensitive: `work_dir` is a `PathBuf`, compared
    // by component, so a trailing slash is invisible. Kept beside the declared-duration rows
    // it now sits next to conceptually — both are "compare by value".
    let src = "service a { work_dir \"/repo\"; trigger none; run { run_cmd \"x\" } }\n";
    assert_eq!(
        drift(src, &src.replace("/repo", "/repo/")),
        Vec::<String>::new()
    );
}

/// A [`SettingsSchema`](afkd_config::SettingsSchema) that declares **nothing** — every kind
/// returns `&[]`. The seam's off-switch: under it the byte-compare underneath is visible, so
/// the new behaviour above is provably *caused by the declaration*, not by parsing scalars.
struct DeclaresNothing;

impl afkd_config::SettingsSchema for DeclaresNothing {
    fn trigger_duration_keys(&self, _kind: &str) -> &[&str] {
        &[]
    }
    fn worker_duration_keys(&self, _worker_kind: &str) -> &[&str] {
        &[]
    }
}

#[test]
fn a_provider_that_declares_nothing_keeps_the_byte_compare() {
    // A schema that declares nothing gets today's behaviour, by construction: `every "60s"`
    // vs `every "1m"` drifts. Together with the row above — same config, real schema, no
    // drift — this proves the mechanism is declaration-driven.
    let old = load_src("service a { trigger interval { every \"60s\" } run { run_cmd \"x\" } }\n");
    let new = load_src("service a { trigger interval { every \"1m\" } run { run_cmd \"x\" } }\n");
    let cor = ConfigOfRecord {
        config: old,
        ..Default::default()
    };
    let r = super::reconcile(&cor, &new, &all_running(&cor.config), &DeclaresNothing);
    assert_eq!(
        r.changed,
        names(&["a"]),
        "with nothing declared, a respelled scalar is (still) drift"
    );
}

/// A schema that declares a worker duration key `poll`, so the [`AgentOverride`] residual is
/// reachable — no real worker declares one today.
struct DeclaresAWorkerDuration;

impl afkd_config::SettingsSchema for DeclaresAWorkerDuration {
    fn trigger_duration_keys(&self, _kind: &str) -> &[&str] {
        &[]
    }
    fn worker_duration_keys(&self, _worker_kind: &str) -> &[&str] {
        &["poll"]
    }
}

#[test]
fn the_worker_override_tree_stays_byte_compared() {
    // RESIDUAL (decision 3, pinned): the seam canonicalizes an agent **definition**'s worker
    // settings but *not* a call-site `run_agent a { worker { … } }` override — `variant_name`
    // hashes that tree verbatim to mint the anonymous variant's identity (ADR-0007 §5.1), so
    // canonicalizing one side and not the other would split the two notions of "the same
    // agent". Under a schema that declares `poll` a duration:
    let with = |defn: &str, over: &str| {
        format!(
            "agent coder {{ worker test-worker {{ poll {defn} }} }}\n\
             service a {{ trigger none; run {{ run_agent coder {{ worker {{ poll {over} }} }} }} }}\n"
        )
    };
    let reconcile_with = |old: &str, new: &str| {
        let cor = ConfigOfRecord {
            config: load_src(old),
            ..Default::default()
        };
        super::reconcile(
            &cor,
            &load_src(new),
            &all_running(&cor.config),
            &DeclaresAWorkerDuration,
        )
        .changed
    };
    // On the **definition** side the declared key is canonicalized: `1m` and `60s` agree.
    assert_eq!(
        reconcile_with(&with("1m", "1m"), &with("60s", "1m")),
        Vec::<String>::new(),
        "a declared duration on the agent definition compares by value"
    );
    // On the **override** side it is not: the same respelling drifts, because the override
    // tree is compared byte-for-byte to keep it in step with `variant_name`.
    assert_eq!(
        reconcile_with(&with("1m", "1m"), &with("1m", "60s")),
        names(&["a"]),
        "a respelling inside the call-site override tree stays drift"
    );
}

// --- Documented residuals: the status quo, pinned ---------------------------
//
// Today's behaviour is locked below, so a later change that changes one has to change a
// test on purpose rather than by accident.

#[test]
fn a_reordered_settings_block_still_drifts() {
    // RESIDUAL (accepted): a `SettingsTree`'s entry order is documented as *meaningful*
    // (a lifecycle sequence), so it must drift. The list `StripSpans` does canonicalize
    // is an agent's `skills`, whose order is documented as meaningless — that half of
    // this row retired to `a_reordered_skills_list_never_drifts`.
    let src = "agent coder { worker claude { skills one two; model opus; effort high } }\nservice a { trigger none; run { run_agent coder } }\n";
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
//
// The generator's alphabet is the ceiling on what the properties can catch, so it emits
// every body-bearing step (`in_sandbox`, `if`/`else`, `in_env`, `in_worktree`,
// `in_parallel`, `times`), nested to arbitrary depth, and its `run_workflow` call graph
// is **unconstrained**: it contains cycles and diamonds. The oracle terminates on them
// because every descent sits behind a set insert (see `walk_leaf`/`add_sandbox`), which
// is its counterpart to `collect_reachable_refs`'s `seen_workflows` guard. Which steps
// the alphabet holds is a compile-time contract, in [`alphabet`].
//
// The *mutation* alphabet is the other ceiling, and the sharper one:
// `one_mutation_drifts_exactly_the_reaching_set` can only catch the drift it knows how to
// introduce, so a semantic field no [`gen::Mutation`] perturbs is a false negative the
// property cannot see — however many cases it runs. Which of the model's fields the ops
// reach, and which are deliberately excused, is a compile-time contract too, in
// [`surface`].
//
// The *style* alphabet is the anti-false-**positive** ceiling, symmetrically: a rewrite the
// renderer cannot produce is one no property can prove harmless. It carries thirteen axes, and
// they do not all assert the same thing — a rewrite that permutes a definition vector is
// still a no-op for every service, but it is not the same `Config`. That is why P1 is two
// properties, and which axis is asserted under which is a compile-time contract as well, in
// [`style_axes`].

mod gen {
    //! A generated config graph, its two-style renderer, and the reachability oracle.

    use std::collections::HashSet;

    /// The `network` values a generated sandbox cycles through. Three, so a mutation
    /// always has somewhere else to go.
    const NETS: [&str; 3] = ["none", "loopback", "host"];

    /// A service's `work_dir`. **Absolute**, which is what `validate` demands of the key
    /// once it is declared (`reject_relative_service_work_dir`).
    pub(crate) const WORK_DIRS: [&str; 3] = ["/w0", "/w1", "/w2"];

    /// The top-level `runs_dir` a generated config declares — the one **process-global**
    /// the mutation alphabet moves. Absolute, like [`WORK_DIRS`], and three, so a mutation
    /// always has somewhere else to go.
    pub(crate) const RUNS_DIRS: [&str; 3] = ["/r0", "/r1", "/r2"];

    /// An agent's `timeout`. Typed as a `Duration` by the loader, so these are three
    /// distinct *values*, not three spellings of one.
    pub(crate) const TIMEOUTS: [&str; 3] = ["1m", "2m", "3m"];

    /// A trigger kind and the settings key that rides it — a `fswatch` never spells `every`.
    /// Both keys take a duration scalar, so [`TRIGGER_VALUES`] is shared between them.
    ///
    /// The loader validates neither: the core is vendor-blind (ADR-0006 §5), the per-kind
    /// key whitelists belong to the app's trigger factories, and this matrix builds no
    /// trigger. Should that ever change, `trigger_kind` breaks loudly in `load_src`.
    pub(crate) const TRIGGERS: [(&str, &str); 2] = [("interval", "every"), ("fswatch", "debounce")];

    /// A trigger setting's value: a duration its provider **declares**, so the reload
    /// compares it by value. `an_undeclared_key_that_looks_like_a_duration_still_drifts` is
    /// what keeps an *undeclared* look-alike drifting.
    pub(crate) const TRIGGER_VALUES: [&str; 3] = ["1m", "5m", "10m"];

    /// Rewrite a compact duration (`1m`) as whole milliseconds (`60000ms`), or leave it as
    /// written. The renderer's spelling choice for every duration-typed value: an agent's
    /// `timeout` and a trigger's declared setting, under [`Style::duration_millis`] and (for
    /// the trigger) [`Mutation::TriggerSettingRespelled`]. Every [`TIMEOUTS`]/[`TRIGGER_VALUES`]
    /// entry differs textually between the two forms, so respelling is always a byte edit.
    pub(crate) fn spell_duration(compact: &str, as_millis: bool) -> String {
        if !as_millis {
            return compact.to_string();
        }
        let split = compact
            .find(|c: char| !c.is_ascii_digit())
            .expect("a duration literal has a unit");
        let (num, unit) = compact.split_at(split);
        let n: u64 = num.parse().expect("a duration literal starts with digits");
        let ms = match unit {
            "ms" => n,
            "s" => n * 1_000,
            "m" => n * 60_000,
            "h" => n * 3_600_000,
            other => panic!("unhandled duration unit `{other}`"),
        };
        format!("{ms}ms")
    }

    /// An agent's `worker <kind>`: an opaque routing token the core stores and never
    /// interprets (ADR-0006 §5), so a second kind loads exactly as `claude` does.
    pub(crate) const WORKER_KINDS: [&str; 3] = ["claude", "codex", "test-worker"];

    /// The skill pool, one wider than the longest list [`normalize`] leaves on an agent, so
    /// `skill_added` always has somewhere to go. Four, so the lists it leaves are two *or
    /// three* long: `skill_reordered`'s `swap(0, 1)` must be shown to be a reorder rather
    /// than a reverse. `props::arb_agent` draws up to pool-many indices, and `normalize`
    /// clamps.
    pub(crate) const SKILLS: [&str; 4] = ["sk0", "sk1", "sk2", "sk3"];

    /// A body text no generated step ever spells, so appending it is always an edit.
    pub(crate) const MARKER: &str = "mutation-marker";

    /// The terminal `run_cmd` [`normalize`] appends to every service body. No generated
    /// command can spell it (`props::word` is `[a-z]{1,5}`), so a body's last two steps
    /// always differ and `step_reordered`'s swap is *provably* an edit — a swap that
    /// silently no-opped would fail P2 spuriously, not pass it vacuously.
    const TAIL: &str = "tail-step";

    /// A step that names at most one shared resource.
    #[derive(Debug, Clone)]
    pub(crate) enum GenLeaf {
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

    /// One step of a generated body: a leaf, or one of the six body-bearing wrappers,
    /// which nest freely. Every wrapper [`Step`](afkd_config::Step) the loaded model has
    /// is here, because a body the generator cannot build is a recursion
    /// `collect_reachable_refs` is never asked to make. See [`super::alphabet`] for the
    /// rule that decides what is in the alphabet and what is left out.
    ///
    /// `Guarded` holds *both* `if` arms: an empty `else_body` renders as a bare `if`, so
    /// both `Step::If` shapes are generated.
    #[derive(Debug, Clone)]
    pub(crate) enum GenStep {
        Leaf(GenLeaf),
        /// `in_sandbox sb<i> { … }` — the one wrapper that names a shared resource.
        Sandboxed(usize, Vec<GenStep>),
        /// `if is_file "/g" { … } [else { … }]`
        Guarded(Vec<GenStep>, Vec<GenStep>),
        /// `in_env { E "v" } { … }`
        InEnv(Vec<GenStep>),
        /// `in_worktree "main" { … }`
        InWorktree(Vec<GenStep>),
        /// `in_parallel { … }`
        InParallel(Vec<GenStep>),
        /// `times 2 { … }`
        Repeat(Vec<GenStep>),
    }

    impl GenStep {
        /// The config keyword this step renders as, or `None` for a leaf. Names the
        /// wrapper kinds the shape assertions count.
        pub(crate) fn wrapper_kind(&self) -> Option<&'static str> {
            match self {
                GenStep::Leaf(_) => None,
                GenStep::Sandboxed(_, _) => Some("in_sandbox"),
                GenStep::Guarded(_, _) => Some("if"),
                GenStep::InEnv(_) => Some("in_env"),
                GenStep::InWorktree(_) => Some("in_worktree"),
                GenStep::InParallel(_) => Some("in_parallel"),
                GenStep::Repeat(_) => Some("times"),
            }
        }

        /// The nested bodies this step carries, outermost-arm first (`if` carries two).
        fn bodies(&self) -> Vec<&[GenStep]> {
            match self {
                GenStep::Leaf(_) => Vec::new(),
                GenStep::Guarded(body, else_body) => vec![body, else_body],
                GenStep::Sandboxed(_, body)
                | GenStep::InEnv(body)
                | GenStep::InWorktree(body)
                | GenStep::InParallel(body)
                | GenStep::Repeat(body) => vec![body],
            }
        }
    }

    #[derive(Debug, Clone)]
    pub(crate) struct GenSandbox {
        pub net: usize,
        pub const_ref: Option<usize>,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct GenAgent {
        /// Index into [`WORKER_KINDS`].
        pub worker_kind: usize,
        /// Index into [`TIMEOUTS`].
        pub timeout: usize,
        /// Indices into [`SKILLS`]; sorted, deduped, and non-empty after [`normalize`].
        pub skills: Vec<usize>,
        pub model: String,
        pub const_ref: Option<usize>,
    }

    /// A service's `trigger <kind> { <key> <value> }`. The settings key rides the kind, so
    /// `trigger_kind` moves both and `trigger_setting` moves only the value.
    #[derive(Debug, Clone)]
    pub(crate) struct GenTrigger {
        /// Index into [`TRIGGERS`] — the kind *and* its settings key.
        pub kind: usize,
        /// Index into [`TRIGGER_VALUES`].
        pub value: usize,
        /// Render the duration value in the *other* spelling than [`Style::duration_millis`]
        /// asks for — the `<n>ms`-vs-compact choice is `style.duration_millis ^ respelled`, so
        /// the style axis and [`Mutation::TriggerSettingRespelled`] compose. The generator
        /// always emits `false`; only the mutation sets it, so a respelling is a byte edit
        /// that means the same cadence.
        pub respelled: bool,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct GenService {
        /// Index into [`WORK_DIRS`].
        pub work_dir: usize,
        pub autostart: bool,
        pub persist_runs: bool,
        pub trigger: GenTrigger,
        /// The environment bindings' **values**; binding `k` is named `E<k>` at render, so
        /// `validate_env_block`'s per-block name uniqueness holds structurally. Non-empty
        /// after [`normalize`].
        pub env: Vec<String>,
        /// The **service-level** `sandbox NAME` key — the dependency the closure used to
        /// miss, so the generator emits it beside the `in_sandbox` form.
        pub sandbox_key: Option<usize>,
        pub body: Vec<GenStep>,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct GenConfig {
        pub consts: Vec<String>,
        pub sandboxes: Vec<GenSandbox>,
        pub agents: Vec<GenAgent>,
        pub workflows: Vec<Vec<GenStep>>,
        pub services: Vec<GenService>,
        /// Index into [`RUNS_DIRS`]: the top-level `runs_dir` directive, the one
        /// process-global slot. Not a definition group — there is exactly one of it — so
        /// it is rendered ahead of the four rotatable groups and never permuted.
        pub runs_dir: usize,
    }

    /// How a [`GenConfig`] is written out. Every axis is a *semantic no-op rewrite*: two
    /// styles of one graph describe the same services, reaching the same definitions.
    ///
    /// Twelve of the thirteen preserve `behaves_the_same`. Eleven of those preserve the
    /// narrower `semantically_eq` outright; [`duration_millis`] preserves it only *after* the
    /// schema canonicalizes provider-declared durations (an opaque `every 1m` written
    /// `every 60000ms` is not span-equal, but is the same cadence), which is what makes it a
    /// `Preserving` axis under the reload's real notion of equality. The thirteenth,
    /// [`rotate`], permutes the definition vectors, so the two `Config`s are **not** equal
    /// even though no service drifts — which is exactly why P1 is two properties. Which axis
    /// lands in which is a compile-time contract, in [`super::style_axes`].
    ///
    /// [`rotate`]: Style::rotate
    /// [`duration_millis`]: Style::duration_millis
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Style {
        /// Spaces per nesting level, `0..4`.
        pub indent: usize,
        /// Terminate a value-terminated statement with `;` as well as a newline.
        pub semicolons: bool,
        pub comments: Comments,
        /// A blank line above every definition.
        pub blank_lines: bool,
        /// Every block on one line.
        pub inline_blocks: bool,
        /// Trailing horizontal whitespace on every line.
        pub trailing_ws: bool,
        /// `\r\n` line endings. The lexer folds `\r` into horizontal whitespace, so CRLF
        /// leaves the token stream untouched.
        pub crlf: bool,
        pub const_form: ConstForm,
        pub order: Order,
        pub files: Files,
        /// Write every duration-typed value — an agent `timeout`, a trigger's declared
        /// setting — as `<n>ms` instead of the compact unit. Preserves *behaviour* but not
        /// span-equality on the opaque trigger scalar, so it is the one `Preserving` axis that
        /// needs the schema's canonicalization to compare equal (ADR-0028 amendment).
        pub duration_millis: bool,
        /// Reverse the textual order of every **service-level** `env { }` block's binding
        /// statements, each `E<k>` name staying paired with its value. The runtime resolves
        /// bindings through a name-keyed `BTreeMap` and a duplicate key is a load-time fault,
        /// so reordering distinct keys leaves the environment identical — a `semantically_eq`
        /// no-op, a member of P1a. (The `in_env` operand is a fixed single binding, so this
        /// axis does not touch it; that class is hand-locked.)
        pub env_reverse: bool,
        /// Rotate each definition group left by one — the **only** axis that permutes a
        /// `Config` vector, and so the only member of P1b.
        pub rotate: bool,
    }

    /// Where a rendered file carries its comments.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Comments {
        None,
        /// One `# a note` line above every definition.
        Above,
        /// A three-line rule above every definition, a bare `#` — the empty comment —
        /// included.
        Banner,
        /// ` # note` appended to **every** line. Safe wherever a line ends: a `#` runs to
        /// the newline and no rendered line ever ends inside a string, so this composes
        /// with `inline_blocks` too.
        Trailing,
    }

    /// How a reference to `const C<k>` is spelled at its use sites.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ConstForm {
        /// `@{Ck}`, interpolated into the surrounding string.
        Braced,
        /// A bare `@Ck` at the one site that can take it — an agent's `model`. A bare
        /// reference splices a **whole atom** (`consts.rs`), while a sandbox's
        /// `read_only "/ro/@{Ck}"` and a command's `run_cmd "text @{Ck}"` both sit inside a
        /// string with surrounding text, so those two stay braced.
        Bare,
        /// The const's value, written literally at every site. The `const` definition is
        /// still emitted, so [`Mutation::ConstValue`] still renders a byte difference even
        /// when nothing references it.
        Inlined,
    }

    /// The order the definition groups are written in. **Across** kinds only: within a
    /// kind the order never moves, so `Config`'s per-kind vectors are identical either way.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Order {
        /// Every const, then every sandbox, agent, workflow, service.
        Source,
        /// Round-robin across the five groups, so a workflow sits between an agent and a
        /// service.
        Interleaved,
    }

    /// Whether the definitions live in one file or are split across two `include`s.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Files {
        Single,
        /// Two contiguous chunks moved into `p1.conf`/`p2.conf`, each replaced in the root
        /// by an `include` at its own position.
        Split,
    }

    /// Clamp every generated index into range, so the generated config always loads, and
    /// establish the four invariants that make **every** [`Mutation::apply`] arm a
    /// guaranteed edit:
    ///
    /// 1. at least two sandboxes, so `sandbox_key` has somewhere else to point;
    /// 2. at least one `env` binding per service, so `env_value`/`env_removed` bite;
    /// 3. between two and `SKILLS.len() - 1` skills per agent, so `skill_removed` has one to
    ///    drop, `skill_added` a pool index to add, and `skill_reordered` two entries to swap
    ///    — the list is padded up with the smallest free pool indices. Two is what makes
    ///    `skill_reordered` a guaranteed edit;
    /// 4. every service body ends with the [`TAIL`] leaf, so it is at least two steps long,
    ///    its last two steps differ, and `step_deleted` can never empty a `run` block.
    ///
    /// Each invariant narrows the drawn shape — the one-sandbox, no-`env`, no-`skills` and
    /// one-skill services and agents are no longer generated — and each lost shape reappears
    /// as a *mutated* config (`env_removed` empties a block, `skill_removed` pops a list to
    /// one). That is the price of op totality, paid deliberately.
    ///
    /// The workflow call graph is left **unconstrained**: `wf<i>` may call any `wf<j>`,
    /// itself included, so the generator reaches cycles and diamonds. Nothing downstream
    /// assumed the acyclicity this used to force:
    ///
    /// - [`reach_of`] is a walk over a graph that may now contain cycles. It terminates
    ///   because every recursive descent sits behind a set insert — `r.workflows.insert(w)`
    ///   before descending into `cfg.workflows[w]`, `r.sandboxes.insert(sb)` before reading
    ///   its const — so each workflow's body is entered at most once and the recursion depth
    ///   is bounded by the number of workflows. This is the oracle's counterpart to
    ///   `collect_reachable_refs`'s `seen_workflows` guard.
    /// - [`render`] emits each workflow definition once and never inlines a call, and no
    ///   load-time walker follows `run_workflow` edges, so a cyclic config loads. Forward
    ///   and backward references both already parse (see the hand tests above).
    pub(crate) fn normalize(cfg: &mut GenConfig) {
        // Invariant 1. The strategy draws `2..4`; a hand-built graph with fewer is repaired.
        while cfg.sandboxes.len() < 2 {
            cfg.sandboxes.push(GenSandbox {
                net: 0,
                const_ref: None,
            });
        }
        cfg.runs_dir %= RUNS_DIRS.len();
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
            ag.worker_kind %= WORKER_KINDS.len();
            ag.timeout %= TIMEOUTS.len();
            // Invariant 3: a sorted, deduped list of two..=`SKILLS.len() - 1` entries —
            // never the whole pool, so `skill_added` keeps a free index, and never shorter
            // than the pair `skill_reordered` swaps.
            for sk in &mut ag.skills {
                *sk %= SKILLS.len();
            }
            ag.skills.sort_unstable();
            ag.skills.dedup();
            ag.skills.truncate(SKILLS.len() - 1);
            for free in 0..SKILLS.len() {
                if ag.skills.len() >= 2 {
                    break;
                }
                if !ag.skills.contains(&free) {
                    ag.skills.push(free);
                }
            }
            ag.skills.sort_unstable();
            cref(&mut ag.const_ref);
        }
        let base = || {
            GenStep::Leaf(GenLeaf::Cmd {
                text: "base".into(),
                const_ref: None,
            })
        };
        for body in &mut cfg.workflows {
            if body.is_empty() {
                body.push(base());
            }
            fix_body(body, nc, ns, na, nw);
        }
        for svc in &mut cfg.services {
            svc.work_dir %= WORK_DIRS.len();
            svc.trigger.kind %= TRIGGERS.len();
            svc.trigger.value %= TRIGGER_VALUES.len();
            if let Some(sb) = &mut svc.sandbox_key {
                *sb %= ns;
            }
            // Invariant 2.
            if svc.env.is_empty() {
                svc.env.push("base".into());
            }
            if svc.body.is_empty() {
                svc.body.push(base());
            }
            // Invariant 4, idempotently: re-normalizing a graph appends no second tail.
            if !ends_with_tail(&svc.body) {
                svc.body.push(tail_step());
            }
            fix_body(&mut svc.body, nc, ns, na, nw);
        }
    }

    fn tail_step() -> GenStep {
        GenStep::Leaf(GenLeaf::Cmd {
            text: TAIL.into(),
            const_ref: None,
        })
    }

    fn ends_with_tail(body: &[GenStep]) -> bool {
        matches!(body.last(), Some(GenStep::Leaf(GenLeaf::Cmd { text, .. })) if text == TAIL)
    }

    fn fix_body(body: &mut [GenStep], nc: usize, ns: usize, na: usize, nw: usize) {
        for step in body {
            fix_step(step, nc, ns, na, nw);
        }
    }

    fn fix_step(step: &mut GenStep, nc: usize, ns: usize, na: usize, nw: usize) {
        match step {
            GenStep::Leaf(l) => fix_leaf(l, nc, na, nw),
            GenStep::Sandboxed(sb, body) => {
                *sb %= ns;
                fix_body(body, nc, ns, na, nw);
            }
            GenStep::Guarded(body, else_body) => {
                fix_body(body, nc, ns, na, nw);
                fix_body(else_body, nc, ns, na, nw);
            }
            GenStep::InEnv(body)
            | GenStep::InWorktree(body)
            | GenStep::InParallel(body)
            | GenStep::Repeat(body) => fix_body(body, nc, ns, na, nw),
        }
    }

    fn fix_leaf(leaf: &mut GenLeaf, nc: usize, na: usize, nw: usize) {
        match leaf {
            GenLeaf::Cmd { text: _, const_ref } => {
                if let Some(k) = const_ref {
                    *k %= nc;
                }
            }
            GenLeaf::Agent(a) => *a %= na,
            GenLeaf::Workflow(w) => *w %= nw,
        }
    }

    // --- Rendering ----------------------------------------------------------

    /// The guard every generated `if` carries. A constant command step naming no shared
    /// resource, exactly as `collect_guard_refs` contributes nothing today.
    const GUARD: &str = "if is_file \"/g\"";

    /// A rendered statement: a leaf line, a `header { body }` block, an `if`/`else`, or
    /// `in_env`'s two consecutive blocks.
    enum Stmt {
        Leaf(String),
        Block(String, Vec<Stmt>),
        IfElse(String, Vec<Stmt>, Vec<Stmt>),
        /// `in_env { <bindings> } { <body> }` — the one two-block step.
        EnvBlock(Vec<Stmt>, Vec<Stmt>),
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
            // The same two-close dance as `IfElse`, with `" {"` in place of `" else {"`:
            // the body block opens on the line the bindings block closed on.
            Stmt::EnvBlock(bindings, body) => {
                emit_open("in_env", st, &pad, out);
                emit_body(bindings, st, depth, out);
                emit_close(st, &pad, out);
                out.push_str(" {");
                emit_body(body, st, depth, out);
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

    /// What a definition is rendered against: the graph a const reference resolves in, and
    /// the style that decides how the reference is spelled.
    struct Ctx<'a> {
        cfg: &'a GenConfig,
        st: &'a Style,
    }

    impl Ctx<'_> {
        /// `const C<k>` as it is written **inside a string**, where a bare `@Ck` cannot go.
        fn interpolated(&self, k: usize) -> String {
            match self.st.const_form {
                ConstForm::Inlined => self.cfg.consts[k].clone(),
                ConstForm::Braced | ConstForm::Bare => format!("@{{C{k}}}"),
            }
        }
    }

    fn leaf_stmt(cx: &Ctx, leaf: &GenLeaf) -> Stmt {
        Stmt::Leaf(match leaf {
            GenLeaf::Cmd { text, const_ref } => match const_ref {
                Some(k) => format!("run_cmd \"{text} {}\"", cx.interpolated(*k)),
                None => format!("run_cmd \"{text}\""),
            },
            GenLeaf::Agent(a) => format!("run_agent ag{a}"),
            GenLeaf::Workflow(w) => format!("run_workflow wf{w}"),
        })
    }

    fn body_stmts(cx: &Ctx, body: &[GenStep]) -> Vec<Stmt> {
        body.iter().map(|step| step_stmt(cx, step)).collect()
    }

    /// The wrappers' own operands (`times 2`, the worktree rev, the `in_env` bindings) are
    /// **fixed, not generated**: none is an edge in the dependency closure — the walker
    /// binds `times`/`rev`/`bindings` to `_` — so varying them would dilute the sample for
    /// no oracle coverage. The `in_env` value is deliberately a literal and never `@{Ck}`:
    /// a const reference there is a genuinely new edge, and a different card.
    fn step_stmt(cx: &Ctx, step: &GenStep) -> Stmt {
        match step {
            GenStep::Leaf(l) => leaf_stmt(cx, l),
            GenStep::Sandboxed(sb, body) => {
                Stmt::Block(format!("in_sandbox sb{sb}"), body_stmts(cx, body))
            }
            // An empty else-arm renders as no `else` clause at all.
            GenStep::Guarded(body, else_body) if else_body.is_empty() => {
                Stmt::Block(GUARD.into(), body_stmts(cx, body))
            }
            GenStep::Guarded(body, else_body) => Stmt::IfElse(
                GUARD.into(),
                body_stmts(cx, body),
                body_stmts(cx, else_body),
            ),
            GenStep::InEnv(body) => {
                Stmt::EnvBlock(vec![Stmt::Leaf("E \"v\"".into())], body_stmts(cx, body))
            }
            GenStep::InWorktree(body) => {
                Stmt::Block("in_worktree \"main\"".into(), body_stmts(cx, body))
            }
            GenStep::InParallel(body) => Stmt::Block("in_parallel".into(), body_stmts(cx, body)),
            GenStep::Repeat(body) => Stmt::Block("times 2".into(), body_stmts(cx, body)),
        }
    }

    /// The root file of every render; `render`'s first entry, as [`super::load_files`] wants.
    pub(crate) const ROOT_FILE: &str = "afkd.conf";

    /// Write `cfg` out in the given `style`, as a **file set** — `files[0]` is the root.
    ///
    /// Every definition carries its own name (`sandbox sb1 { … }`), so an axis that moves a
    /// statement — [`Order`], [`Files`], [`Style::rotate`] — never renames anything: the two
    /// renderings describe the same services reaching the same definitions, and eleven of
    /// the thirteen axes describe the very same [`Config`](afkd_config::Config) (the twelfth,
    /// [`Style::duration_millis`], one canonicalization away from it).
    pub(crate) fn render(cfg: &GenConfig, st: &Style) -> Vec<(String, String)> {
        split_files(definitions(cfg, st), st)
            .into_iter()
            .map(|(name, defs)| (name, decorate(&emit_file(&defs, st), st)))
            .collect()
    }

    /// The definition statements of `cfg`, grouped by kind and then laid out by [`Order`]
    /// and [`Style::rotate`].
    fn definitions(cfg: &GenConfig, st: &Style) -> Vec<Stmt> {
        let cx = &Ctx { cfg, st };
        let work_dir_key = "work_dir";
        let run_key = "run";

        let consts: Vec<Stmt> = cfg
            .consts
            .iter()
            .enumerate()
            .map(|(i, value)| Stmt::Leaf(format!("const C{i} \"{value}\"")))
            .collect();
        let sandboxes: Vec<Stmt> = cfg
            .sandboxes
            .iter()
            .enumerate()
            .map(|(i, sb)| {
                let mut body = vec![Stmt::Leaf(format!("network {}", NETS[sb.net]))];
                if let Some(k) = sb.const_ref {
                    body.push(Stmt::Leaf(format!(
                        "read_only \"/ro/{}\"",
                        cx.interpolated(k)
                    )));
                }
                Stmt::Block(format!("sandbox sb{i}"), body)
            })
            .collect();
        let agents = cfg
            .agents
            .iter()
            .enumerate()
            .map(|(i, ag)| {
                let mut worker = vec![model_stmt(cx, ag)];
                // `skills` renders **last inside the worker block**: the list reader is
                // greedy but stops at the `}` (the shape `grammar.rs` proves with
                // `worker test-worker { skills code/review git/commit }`). `skill_removed`
                // can empty the list, and then the key is omitted altogether.
                if !ag.skills.is_empty() {
                    let list: Vec<&str> = ag.skills.iter().map(|s| SKILLS[*s]).collect();
                    worker.push(Stmt::Leaf(format!("skills {}", list.join(" "))));
                }
                Stmt::Block(
                    format!("agent ag{i}"),
                    vec![
                        // A typed `Duration` field, so the two spellings are already equal to
                        // the loader — but the axis still writes both, exercising the seam on
                        // the typed side too.
                        Stmt::Leaf(format!(
                            "timeout {}",
                            spell_duration(TIMEOUTS[ag.timeout], st.duration_millis)
                        )),
                        Stmt::Block(format!("worker {}", WORKER_KINDS[ag.worker_kind]), worker),
                    ],
                )
            })
            .collect();
        let workflows = cfg
            .workflows
            .iter()
            .enumerate()
            .map(|(i, steps)| Stmt::Block(format!("workflow wf{i}"), body_stmts(cx, steps)))
            .collect();
        let services = cfg
            .services
            .iter()
            .enumerate()
            .map(|(i, svc)| {
                let (kind, key) = TRIGGERS[svc.trigger.kind];
                let mut body = vec![
                    Stmt::Leaf(format!("{work_dir_key} \"{}\"", WORK_DIRS[svc.work_dir])),
                    Stmt::Leaf(format!("autostart {}", svc.autostart)),
                    Stmt::Leaf(format!("persist_runs {}", svc.persist_runs)),
                    Stmt::Block(
                        format!("trigger {kind}"),
                        vec![Stmt::Leaf(format!(
                            "{key} {}",
                            // The spelling is `style.duration_millis ^ trigger.respelled`, so
                            // the style axis and the respelling mutation compose.
                            spell_duration(
                                TRIGGER_VALUES[svc.trigger.value],
                                st.duration_millis ^ svc.trigger.respelled,
                            )
                        ))],
                    ),
                ];
                if let Some(sb) = svc.sandbox_key {
                    body.push(Stmt::Leaf(format!("sandbox sb{sb}")));
                }
                // `env_removed` can empty the block, and then the key is omitted altogether.
                if !svc.env.is_empty() {
                    let mut bindings: Vec<Stmt> = svc
                        .env
                        .iter()
                        .enumerate()
                        .map(|(k, v)| Stmt::Leaf(format!("E{k} \"{v}\"")))
                        .collect();
                    // Reverse the **already-built** leaf list — `E<k>` stays paired with
                    // the value it was `enumerate`d with, so the two renders describe the
                    // identical binding set in swapped textual order (`env { E1 "v1" E0
                    // "v0" }`). Reversing `svc.env` ahead of `.enumerate()` would instead
                    // re-pair the names and be a real environment change; this must not.
                    if st.env_reverse {
                        bindings.reverse();
                    }
                    body.push(Stmt::Block("env".into(), bindings));
                }
                body.push(Stmt::Block(run_key.into(), body_stmts(cx, &svc.body)));
                Stmt::Block(format!("service sv{i}"), body)
            })
            .collect();

        // The process-global lead, ahead of the consts and untouched by `rotate`/
        // `Interleaved`: there is one `runs_dir` slot, so moving it among the definition
        // groups would model nothing. The axes that matter to it are the line-wise ones —
        // `Comments`, `blank_lines`, `crlf`, `semicolons` — which still reach it here, and
        // they are the whole risk of a field that must not compare by span. Under
        // `Files::Split` it stays in the root file: `split_files` splits the *tail* off, so
        // `defs[0]` never rides `p1.conf`/`p2.conf`, and no `include` coverage is claimed
        // for the directive.
        let runs_dir = Stmt::Leaf(format!("runs_dir \"{}\"", RUNS_DIRS[cfg.runs_dir]));

        // Consts lead, always, in index order — untouched by `rotate`/`Interleaved`.
        // A `const` must be declared before any body reference to it (ADR-0051's
        // declare-before-use rule), so const *position* is no longer a semantic no-op:
        // interleaving or rotating a const past its use would turn a valid config into a
        // load error, which is not what these formatting axes model. The other four
        // kinds reference each other by name (order-independent), so they still exercise
        // the reordering.
        let mut groups = [sandboxes, agents, workflows, services];
        if st.rotate {
            // `normalize` guarantees two sandboxes, so this always permutes at least
            // `Config::sandboxes`. A one-definition group rotates onto itself.
            for group in &mut groups {
                if !group.is_empty() {
                    group.rotate_left(1);
                }
            }
        }
        let rest = match st.order {
            Order::Source => groups.into_iter().flatten().collect(),
            Order::Interleaved => round_robin(groups),
        };
        std::iter::once(runs_dir)
            .chain(consts)
            .chain(rest)
            .collect()
    }

    fn model_stmt(cx: &Ctx, ag: &GenAgent) -> Stmt {
        Stmt::Leaf(match (ag.const_ref, cx.st.const_form) {
            // The one site a whole-atom splice is legal at.
            (Some(k), ConstForm::Bare) => format!("model @C{k}"),
            (Some(k), _) => format!("model \"{}\"", cx.interpolated(k)),
            (None, _) => format!("model \"{}\"", ag.model),
        })
    }

    /// Take one statement from each group in turn until every group is drained. Each
    /// group's own order is preserved, so only the *interleaving* changes.
    fn round_robin(groups: [Vec<Stmt>; 4]) -> Vec<Stmt> {
        let rows = groups.iter().map(Vec::len).max().unwrap_or(0);
        let mut rest: Vec<_> = groups.into_iter().map(Vec::into_iter).collect();
        let mut out = Vec::new();
        for _ in 0..rows {
            for group in &mut rest {
                out.extend(group.next());
            }
        }
        out
    }

    /// Cut `defs` into three contiguous chunks under [`Files::Split`]: chunk 0 stays inline
    /// in the root, chunks 1 and 2 become `p1.conf`/`p2.conf`, each replaced in the root by
    /// an `include` **at its own position**. An include splices at its site, so the
    /// definition order is preserved exactly — which is what keeps this a P1a axis.
    ///
    /// A graph with fewer than three definitions stays single-file rather than emit an
    /// empty include. `normalize` leaves two sandboxes, and every strategy draws at least
    /// one const, agent, workflow and service, so no generated config takes that branch.
    fn split_files(mut defs: Vec<Stmt>, st: &Style) -> Vec<(String, Vec<Stmt>)> {
        let chunk = defs.len() / 3;
        if st.files == Files::Single || chunk == 0 {
            return vec![(ROOT_FILE.into(), defs)];
        }
        let mut p1 = defs.split_off(chunk);
        let p2 = p1.split_off(chunk);
        defs.push(Stmt::Leaf("include \"p1.conf\"".into()));
        defs.push(Stmt::Leaf("include \"p2.conf\"".into()));
        vec![
            (ROOT_FILE.into(), defs),
            ("p1.conf".into(), p1),
            ("p2.conf".into(), p2),
        ]
    }

    fn emit_file(defs: &[Stmt], st: &Style) -> String {
        let mut out = String::new();
        for def in defs {
            match st.comments {
                Comments::Above => out.push_str("# a note\n"),
                Comments::Banner => out.push_str("#\n# --- a section ---\n#\n"),
                Comments::None | Comments::Trailing => {}
            }
            if st.blank_lines {
                out.push('\n');
            }
            emit(def, st, 0, &mut out);
            out.push('\n');
        }
        out
    }

    /// The three axes that are not structural, applied line-wise in this order — CRLF last,
    /// so it also converts the endings the two before it wrote past.
    ///
    /// A trailing comment is safe on *every* line because the lexer runs a `#` only to the
    /// newline, and no rendered line ends inside a string literal.
    fn decorate(src: &str, st: &Style) -> String {
        let mut out = String::new();
        for line in src.lines() {
            out.push_str(line);
            if st.trailing_ws {
                out.push_str("  \t");
            }
            if st.comments == Comments::Trailing {
                out.push_str(" # note");
            }
            out.push('\n');
        }
        match st.crlf {
            true => out.replace('\n', "\r\n"),
            false => out,
        }
    }

    // --- The oracle ---------------------------------------------------------

    /// Everything a service reaches, walked over the **generated** edges — never over
    /// the loaded model, and never through the code under test.
    #[derive(Default)]
    pub(crate) struct Reach {
        pub agents: HashSet<usize>,
        pub workflows: HashSet<usize>,
        pub sandboxes: HashSet<usize>,
        pub consts: HashSet<usize>,
    }

    /// None of the service's other semantic fields is an edge in the dependency closure —
    /// `env` values are literals, `work_dir` is a path, trigger settings are opaque scalars,
    /// and an agent's `timeout`/`skills`/`worker_kind` hang off an agent already reached by
    /// its `run_agent` — so the walk below reads exactly what it always did.
    pub(crate) fn reach_of(cfg: &GenConfig, si: usize) -> Reach {
        let mut r = Reach::default();
        if let Some(sb) = cfg.services[si].sandbox_key {
            add_sandbox(cfg, sb, &mut r);
        }
        walk_body(cfg, &cfg.services[si].body, &mut r);
        r
    }

    fn add_sandbox(cfg: &GenConfig, sb: usize, r: &mut Reach) {
        // One of the two insert guards that make the walk terminate on a cyclic graph:
        // a policy's const is read at most once, however many scopes name it.
        if r.sandboxes.insert(sb) {
            if let Some(k) = cfg.sandboxes[sb].const_ref {
                r.consts.insert(k);
            }
        }
    }

    fn walk_body(cfg: &GenConfig, body: &[GenStep], r: &mut Reach) {
        for step in body {
            walk_step(cfg, step, r);
        }
    }

    /// Arm for arm, this mirrors `collect_reachable_refs`. When the two disagree, one of
    /// them is wrong and P2 says so.
    fn walk_step(cfg: &GenConfig, step: &GenStep, r: &mut Reach) {
        match step {
            GenStep::Leaf(l) => walk_leaf(cfg, l, r),
            GenStep::Sandboxed(sb, body) => {
                add_sandbox(cfg, *sb, r);
                walk_body(cfg, body, r);
            }
            // The guard names nothing; both arms are reachable, so both are walked.
            GenStep::Guarded(body, else_body) => {
                walk_body(cfg, body, r);
                walk_body(cfg, else_body, r);
            }
            GenStep::InEnv(body)
            | GenStep::InWorktree(body)
            | GenStep::InParallel(body)
            | GenStep::Repeat(body) => walk_body(cfg, body, r),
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
                // The insert guard that breaks a `run_workflow` cycle: a workflow's body
                // is entered at most once, so the recursion depth is bounded by the number
                // of workflows however the call graph loops back on itself.
                if r.workflows.insert(*w) {
                    walk_body(cfg, &cfg.workflows[*w], r);
                }
            }
        }
    }

    // --- Shape predicates over a generated graph ----------------------------
    //
    // The alphabet is only as wide as the samples it actually draws. These let the shape
    // tests assert what the strategy reached, rather than what it could in principle.

    /// Every root-to-leaf chain of nested wrapper kinds, over both workflow and service
    /// bodies. `[["times", "in_env"]]` means one leaf sits inside an `in_env` inside a
    /// `times`; a leaf at the top level of a body contributes no chain.
    pub(crate) fn chains(cfg: &GenConfig) -> Vec<Vec<&'static str>> {
        let mut out = Vec::new();
        let bodies = cfg
            .workflows
            .iter()
            .chain(cfg.services.iter().map(|s| &s.body));
        for body in bodies {
            chains_of(body, &mut Vec::new(), &mut out);
        }
        out
    }

    fn chains_of(
        body: &[GenStep],
        prefix: &mut Vec<&'static str>,
        out: &mut Vec<Vec<&'static str>>,
    ) {
        for step in body {
            match step.wrapper_kind() {
                Some(kind) => {
                    prefix.push(kind);
                    for nested in step.bodies() {
                        chains_of(nested, prefix, out);
                    }
                    prefix.pop();
                }
                None if !prefix.is_empty() => out.push(prefix.clone()),
                None => {}
            }
        }
    }

    /// The direct `run_workflow` callees of each workflow, by index.
    fn workflow_edges(cfg: &GenConfig) -> Vec<HashSet<usize>> {
        fn calls(body: &[GenStep], out: &mut HashSet<usize>) {
            for step in body {
                if let GenStep::Leaf(GenLeaf::Workflow(w)) = step {
                    out.insert(*w);
                }
                for nested in step.bodies() {
                    calls(nested, out);
                }
            }
        }
        cfg.workflows
            .iter()
            .map(|body| {
                let mut out = HashSet::new();
                calls(body, &mut out);
                out
            })
            .collect()
    }

    /// The workflows reachable from *any* service — the callers a diamond may be built of.
    fn reached_workflows(cfg: &GenConfig) -> HashSet<usize> {
        (0..cfg.services.len())
            .flat_map(|si| reach_of(cfg, si).workflows)
            .collect()
    }

    /// Some workflow calls itself, directly or through a chain of others.
    pub(crate) fn has_workflow_cycle(cfg: &GenConfig) -> bool {
        let edges = workflow_edges(cfg);
        (0..edges.len()).any(|start| {
            let mut stack: Vec<usize> = edges[start].iter().copied().collect();
            let mut seen: HashSet<usize> = HashSet::new();
            while let Some(w) = stack.pop() {
                if w == start {
                    return true;
                }
                if seen.insert(w) {
                    stack.extend(edges[w].iter().copied());
                }
            }
            false
        })
    }

    /// Two **distinct workflows**, both reachable from some service, both calling a third:
    /// `wf<i> → wf<k> ← wf<j>`. A self-call is not a caller, and a service is not a caller
    /// — a service-level fan-out is not what "diamond" means here.
    pub(crate) fn has_workflow_diamond(cfg: &GenConfig) -> bool {
        let edges = workflow_edges(cfg);
        let reached = reached_workflows(cfg);
        (0..edges.len()).any(|k| {
            (0..edges.len())
                .filter(|&i| i != k && reached.contains(&i) && edges[i].contains(&k))
                .count()
                >= 2
        })
    }

    // --- Mutations ----------------------------------------------------------

    /// The name of every [`Mutation`] op. One place, so [`OPS`], the `surface` coverage
    /// table and `props::arb_mutation`'s uniform draw cannot drift apart.
    pub(crate) mod ops {
        pub(crate) const SERVICE_BODY: &str = "service_body";
        pub(crate) const AGENT_SETTING: &str = "agent_setting";
        pub(crate) const WORKFLOW_BODY: &str = "workflow_body";
        pub(crate) const SANDBOX_POLICY: &str = "sandbox_policy";
        pub(crate) const CONST_VALUE: &str = "const_value";
        pub(crate) const TRIGGER_KIND: &str = "trigger_kind";
        pub(crate) const TRIGGER_SETTING: &str = "trigger_setting";
        pub(crate) const TRIGGER_SETTING_RESPELLED: &str = "trigger_setting_respelled";
        pub(crate) const WORK_DIR: &str = "work_dir";
        pub(crate) const AUTOSTART: &str = "autostart";
        pub(crate) const PERSIST_RUNS: &str = "persist_runs";
        pub(crate) const ENV_VALUE: &str = "env_value";
        pub(crate) const ENV_ADDED: &str = "env_added";
        pub(crate) const ENV_REMOVED: &str = "env_removed";
        pub(crate) const SANDBOX_KEY: &str = "sandbox_key";
        pub(crate) const STEP_REORDERED: &str = "step_reordered";
        pub(crate) const STEP_DELETED: &str = "step_deleted";
        pub(crate) const AGENT_TIMEOUT: &str = "agent_timeout";
        pub(crate) const AGENT_WORKER_KIND: &str = "agent_worker_kind";
        pub(crate) const SKILL_ADDED: &str = "skill_added";
        pub(crate) const SKILL_REMOVED: &str = "skill_removed";
        pub(crate) const SKILL_REORDERED: &str = "skill_reordered";
        pub(crate) const RUNS_DIR: &str = "runs_dir";
    }

    /// Every op, in [`Mutation::all_ops`] order.
    ///
    /// `OPS.len()` is the divisor for draws-per-op: `props::arb_mutation` draws **uniformly**
    /// over this table, so at the repo-wide `DEFAULT_PROPTEST_CASES` of 1024 each op is
    /// expected **≈44 times** (`1024 / 23`, integer division — an expectation per run, not a
    /// guarantee). Widening the alphabet at a fixed case count dilutes the sample by exactly
    /// that much; the deep-fuzz CI job dials `PROPTEST_CASES` up without a source edit.
    /// `props::draws_per_op_matches_the_configured_case_count` keeps that number honest.
    pub(crate) const OPS: [&str; 23] = [
        ops::SERVICE_BODY,
        ops::AGENT_SETTING,
        ops::WORKFLOW_BODY,
        ops::SANDBOX_POLICY,
        ops::CONST_VALUE,
        ops::TRIGGER_KIND,
        ops::TRIGGER_SETTING,
        ops::TRIGGER_SETTING_RESPELLED,
        ops::WORK_DIR,
        ops::AUTOSTART,
        ops::PERSIST_RUNS,
        ops::ENV_VALUE,
        ops::ENV_ADDED,
        ops::ENV_REMOVED,
        ops::SANDBOX_KEY,
        ops::STEP_REORDERED,
        ops::STEP_DELETED,
        ops::AGENT_TIMEOUT,
        ops::AGENT_WORKER_KIND,
        ops::SKILL_ADDED,
        ops::SKILL_REMOVED,
        ops::SKILL_REORDERED,
        ops::RUNS_DIR,
    ];

    /// One edit to exactly one node of the graph. Every op changes the *source*; all but
    /// [`Mutation::SkillReordered`] change its *meaning* too.
    ///
    /// The enum **is** the anti-false-negative net: P2 can only catch drift an op knows how
    /// to introduce. Which model field each op moves — and which fields no op moves, with
    /// the reason — is the compile-time contract in [`super::surface`].
    #[derive(Debug, Clone)]
    pub(crate) enum Mutation {
        // Whole-definition edits.
        ServiceBody(usize),
        AgentSetting(usize),
        WorkflowBody(usize),
        SandboxPolicy(usize),
        ConstValue(usize),

        // The service block's own semantic fields.
        TriggerKind(usize),
        TriggerSetting(usize),
        /// The second op (after [`Mutation::SkillReordered`]) that edits bytes without editing
        /// meaning: it respells the trigger's declared duration in the other unit, which the
        /// reload canonicalizes away. So it drifts **nothing**, and is the mutation-alphabet
        /// half of `super::a_declared_duration_key_respelled_does_not_drift`.
        TriggerSettingRespelled(usize),
        WorkDir(usize),
        /// The one op whose two oracles differ: `autostart` is part of a service's effective
        /// def, so flipping it is `changed` — but it is initial-state-only, so it is never
        /// `stale` (ADR-0028 amendment). See [`Mutation::expect_stale`].
        Autostart(usize),
        /// Flips `persist_runs`. Unlike [`Mutation::Autostart`], a running instance reads it on
        /// every run, so its two oracles agree: it is `changed` **and** `stale`.
        PersistRuns(usize),
        EnvValue(usize),
        EnvAdded(usize),
        EnvRemoved(usize),
        SandboxKey(usize),
        StepReordered(usize),
        StepDeleted(usize),

        // An agent's typed core fields.
        AgentTimeout(usize),
        AgentWorkerKind(usize),
        SkillAdded(usize),
        SkillRemoved(usize),
        /// The one op that is a *byte* edit and not a semantic one: skill order is not
        /// semantic (ADR-0017 §3), so this drifts **nothing**, whatever reaches the agent.
        /// It is the randomized half of `super::drift_and_variant_name_agree_on_the_skills_axis`.
        SkillReordered(usize),

        /// The **process-global** op: it relocates the top-level `runs_dir`, which no
        /// service block reaches and every service's runs hang under, so its reaching set is
        /// the whole config (ADR-0028 amendment). The one op carrying **no index**: there is
        /// a single `runs_dir` slot, so there is no collection to address — it cycles that
        /// slot through [`RUNS_DIRS`].
        RunsDir,
    }

    impl Mutation {
        /// The op's name, as [`OPS`] spells it. Exhaustive, with no `_` arm, so a new variant
        /// does not compile until it is named — and `props::every_mutation_op_is_drawn` then
        /// fails until it is also listed and drawn.
        pub(crate) fn name(&self) -> &'static str {
            match self {
                Mutation::ServiceBody(_) => ops::SERVICE_BODY,
                Mutation::AgentSetting(_) => ops::AGENT_SETTING,
                Mutation::WorkflowBody(_) => ops::WORKFLOW_BODY,
                Mutation::SandboxPolicy(_) => ops::SANDBOX_POLICY,
                Mutation::ConstValue(_) => ops::CONST_VALUE,
                Mutation::TriggerKind(_) => ops::TRIGGER_KIND,
                Mutation::TriggerSetting(_) => ops::TRIGGER_SETTING,
                Mutation::TriggerSettingRespelled(_) => ops::TRIGGER_SETTING_RESPELLED,
                Mutation::WorkDir(_) => ops::WORK_DIR,
                Mutation::Autostart(_) => ops::AUTOSTART,
                Mutation::PersistRuns(_) => ops::PERSIST_RUNS,
                Mutation::EnvValue(_) => ops::ENV_VALUE,
                Mutation::EnvAdded(_) => ops::ENV_ADDED,
                Mutation::EnvRemoved(_) => ops::ENV_REMOVED,
                Mutation::SandboxKey(_) => ops::SANDBOX_KEY,
                Mutation::StepReordered(_) => ops::STEP_REORDERED,
                Mutation::StepDeleted(_) => ops::STEP_DELETED,
                Mutation::AgentTimeout(_) => ops::AGENT_TIMEOUT,
                Mutation::AgentWorkerKind(_) => ops::AGENT_WORKER_KIND,
                Mutation::SkillAdded(_) => ops::SKILL_ADDED,
                Mutation::SkillRemoved(_) => ops::SKILL_REMOVED,
                Mutation::SkillReordered(_) => ops::SKILL_REORDERED,
                Mutation::RunsDir => ops::RUNS_DIR,
            }
        }

        /// One instance of **every** op, all aimed at index `i` — the single source both
        /// `props::arb_mutation` and the census tests draw from, so no op can be forgotten
        /// by one and remembered by the other.
        pub(crate) fn all_ops(i: usize) -> Vec<Mutation> {
            vec![
                Mutation::ServiceBody(i),
                Mutation::AgentSetting(i),
                Mutation::WorkflowBody(i),
                Mutation::SandboxPolicy(i),
                Mutation::ConstValue(i),
                Mutation::TriggerKind(i),
                Mutation::TriggerSetting(i),
                Mutation::TriggerSettingRespelled(i),
                Mutation::WorkDir(i),
                Mutation::Autostart(i),
                Mutation::PersistRuns(i),
                Mutation::EnvValue(i),
                Mutation::EnvAdded(i),
                Mutation::EnvRemoved(i),
                Mutation::SandboxKey(i),
                Mutation::StepReordered(i),
                Mutation::StepDeleted(i),
                Mutation::AgentTimeout(i),
                Mutation::AgentWorkerKind(i),
                Mutation::SkillAdded(i),
                Mutation::SkillRemoved(i),
                Mutation::SkillReordered(i),
                Mutation::RunsDir,
            ]
        }

        /// Clamp the generated index into range for `cfg`.
        ///
        /// The target index is drawn from `props::IDX` independently of the collection sizes
        /// drawn alongside it, so every variant needs an arm against the collection it
        /// addresses — [`apply`](Self::apply) indexes that collection directly. The match has
        /// no `_` arm, so the compiler asks for one.
        pub(crate) fn normalize(&mut self, cfg: &GenConfig) {
            let (services, agents) = (cfg.services.len(), cfg.agents.len());
            match self {
                Mutation::ServiceBody(i)
                | Mutation::TriggerKind(i)
                | Mutation::TriggerSetting(i)
                | Mutation::TriggerSettingRespelled(i)
                | Mutation::WorkDir(i)
                | Mutation::Autostart(i)
                | Mutation::PersistRuns(i)
                | Mutation::EnvValue(i)
                | Mutation::EnvAdded(i)
                | Mutation::EnvRemoved(i)
                | Mutation::SandboxKey(i)
                | Mutation::StepReordered(i)
                | Mutation::StepDeleted(i) => *i %= services,
                Mutation::AgentSetting(i)
                | Mutation::AgentTimeout(i)
                | Mutation::AgentWorkerKind(i)
                | Mutation::SkillAdded(i)
                | Mutation::SkillRemoved(i)
                | Mutation::SkillReordered(i) => *i %= agents,
                Mutation::WorkflowBody(i) => *i %= cfg.workflows.len(),
                Mutation::SandboxPolicy(i) => *i %= cfg.sandboxes.len(),
                Mutation::ConstValue(i) => *i %= cfg.consts.len(),
                // The one op addressing no collection: `runs_dir` is a single
                // process-global slot, so it carries no index and clamps to nothing. Written
                // out rather than swept into a `_` arm the match deliberately lacks.
                Mutation::RunsDir => {}
            }
        }

        /// Apply the edit, returning the mutated graph. Every arm is guaranteed to change
        /// the rendered node (a distinct `network`, a marker command, a suffixed value, a
        /// swapped pair) — on any graph [`normalize`] has seen, which is what its four
        /// invariants buy and what `props::every_mutation_op_actually_edits_the_config`
        /// proves, along with which of the edits are *semantic*.
        pub(crate) fn apply(&self, cfg: &GenConfig) -> GenConfig {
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

                // Each cycles through a table of at least two entries, so each is an edit.
                Mutation::TriggerKind(i) => {
                    out.services[i].trigger.kind =
                        (cfg.services[i].trigger.kind + 1) % TRIGGERS.len()
                }
                Mutation::TriggerSetting(i) => {
                    out.services[i].trigger.value =
                        (cfg.services[i].trigger.value + 1) % TRIGGER_VALUES.len()
                }
                // The generator always emits `respelled: false`, so this flips it `true`:
                // the same cadence, written in the other unit. Every `TRIGGER_VALUES` entry
                // differs textually between its compact and `ms` forms, so it is a byte edit.
                Mutation::TriggerSettingRespelled(i) => {
                    out.services[i].trigger.respelled = !cfg.services[i].trigger.respelled
                }
                Mutation::WorkDir(i) => {
                    out.services[i].work_dir = (cfg.services[i].work_dir + 1) % WORK_DIRS.len()
                }
                Mutation::Autostart(i) => out.services[i].autostart = !cfg.services[i].autostart,
                Mutation::PersistRuns(i) => {
                    out.services[i].persist_runs = !cfg.services[i].persist_runs
                }

                // Invariant 2 leaves a binding to edit and one to drop. An added binding is
                // named `E<len>` at render, which no existing binding can already spell.
                Mutation::EnvValue(i) => out.services[i].env[0].push('z'),
                Mutation::EnvAdded(i) => {
                    let env = &mut out.services[i].env;
                    env.push(format!("added{}", env.len()));
                }
                Mutation::EnvRemoved(i) => {
                    out.services[i].env.pop();
                }
                // Invariant 1 leaves a second sandbox to retarget onto; an unset key takes
                // the first.
                Mutation::SandboxKey(i) => {
                    let sandboxes = cfg.sandboxes.len();
                    out.services[i].sandbox_key = Some(
                        cfg.services[i]
                            .sandbox_key
                            .map_or(0, |sb| (sb + 1) % sandboxes),
                    )
                }
                // Invariant 4: the body is at least two steps long and its last two differ.
                Mutation::StepReordered(i) => {
                    let body = &mut out.services[i].body;
                    let n = body.len();
                    body.swap(n - 2, n - 1);
                }
                Mutation::StepDeleted(i) => {
                    out.services[i].body.remove(0);
                }

                Mutation::AgentTimeout(i) => {
                    out.agents[i].timeout = (cfg.agents[i].timeout + 1) % TIMEOUTS.len()
                }
                Mutation::AgentWorkerKind(i) => {
                    out.agents[i].worker_kind = (cfg.agents[i].worker_kind + 1) % WORKER_KINDS.len()
                }
                // Invariant 3 leaves a pool index free to add and a skill to drop.
                Mutation::SkillAdded(i) => {
                    let skills = &mut out.agents[i].skills;
                    let free = (0..SKILLS.len())
                        .find(|s| !skills.contains(s))
                        .expect("`normalize` leaves a pool index free");
                    skills.push(free);
                    skills.sort_unstable();
                }
                Mutation::SkillRemoved(i) => {
                    out.agents[i].skills.pop();
                }
                // Invariant 3 leaves at least two entries, and they are deduped, so the
                // two swapped are distinct: the *source* always changes. Its *meaning*
                // never does, which is what makes this op the odd one out below.
                Mutation::SkillReordered(i) => out.agents[i].skills.swap(0, 1),

                // Three run bases, so the cycle always lands somewhere else.
                Mutation::RunsDir => out.runs_dir = (cfg.runs_dir + 1) % RUNS_DIRS.len(),
            }
            out
        }

        /// The services this edit must mark **`changed`**, from the generated graph alone:
        /// the ones whose closure contains the mutated node — none, for the one op that
        /// rewrites bytes without moving the definition. Answers *does the definition
        /// differ*; [`Mutation::expect_stale`] answers *would the running instance behave
        /// differently*.
        ///
        /// A service's own block — its trigger, `work_dir`, `autostart`, `env`, `sandbox`
        /// key, and body — is reachable from nothing but the service itself, so
        /// every op aimed at one drifts exactly it.
        pub(crate) fn expect(&self, cfg: &GenConfig) -> Vec<String> {
            let hits = |pred: &dyn Fn(&Reach) -> bool| -> Vec<String> {
                (0..cfg.services.len())
                    .filter(|&si| pred(&reach_of(cfg, si)))
                    .map(|si| format!("sv{si}"))
                    .collect()
            };
            match *self {
                Mutation::ServiceBody(i)
                | Mutation::TriggerKind(i)
                | Mutation::TriggerSetting(i)
                | Mutation::WorkDir(i)
                | Mutation::Autostart(i)
                | Mutation::PersistRuns(i)
                | Mutation::EnvValue(i)
                | Mutation::EnvAdded(i)
                | Mutation::EnvRemoved(i)
                | Mutation::SandboxKey(i)
                | Mutation::StepReordered(i)
                | Mutation::StepDeleted(i) => vec![format!("sv{i}")],
                Mutation::AgentSetting(i)
                | Mutation::AgentTimeout(i)
                | Mutation::AgentWorkerKind(i)
                | Mutation::SkillAdded(i)
                | Mutation::SkillRemoved(i) => hits(&|r| r.agents.contains(&i)),
                // Not a definition change at all: `StripSpans` sorts a `skills` list
                // before the comparison, so no service drifts — not even the ones that
                // reach the agent (ADR-0017 §3).
                Mutation::SkillReordered(_) => vec![],
                // Nor is respelling a declared duration: the reload canonicalizes `every`
                // before comparing, so the same cadence in a different unit drifts nothing
                // (ADR-0028 amendment). The mutation-alphabet half of the acceptance row.
                Mutation::TriggerSettingRespelled(_) => vec![],
                Mutation::WorkflowBody(i) => hits(&|r| r.workflows.contains(&i)),
                Mutation::SandboxPolicy(i) => hits(&|r| r.sandboxes.contains(&i)),
                Mutation::ConstValue(i) => hits(&|r| r.consts.contains(&i)),
                // The one op whose reaching set is the whole config: the run base is not
                // reached *from* anywhere, it is where every service's runs are written
                // (ADR-0028 amendment), so relocating it changes what all of them do.
                Mutation::RunsDir => hits(&|_| true),
            }
        }

        /// The services this edit must mark **`stale`** when they are running: the ones whose
        /// *running instance* would behave differently. Every op that moves the definition at
        /// all moves a field a live instance observes — but one — so `expect_stale == expect`
        /// for every other op, `skill_reordered`'s empty set included.
        ///
        /// Exhaustive, with no `_` arm — like [`Mutation::name`] and [`Mutation::normalize`] —
        /// so a new op does not compile until its author has decided whether the field it moves
        /// is initial-state-only.
        pub(crate) fn expect_stale(&self, cfg: &GenConfig) -> Vec<String> {
            match *self {
                // `autostart` arms a service at boot; nothing reads it afterwards, so the
                // definition differs (`changed`) while the running instance does not
                // (ADR-0028 amendment).
                Mutation::Autostart(_) => vec![],
                // `persist_runs` governs every run, not just boot: a running instance reads it
                // each time, so a flip is stale exactly as it is changed.
                Mutation::PersistRuns(_) => self.expect(cfg),
                // The run base is read on every run too — the `PersistRuns` shape, not the
                // `Autostart` one — so every running service is stale, exactly as it is
                // changed.
                Mutation::RunsDir => self.expect(cfg),
                Mutation::ServiceBody(_)
                | Mutation::AgentSetting(_)
                | Mutation::WorkflowBody(_)
                | Mutation::SandboxPolicy(_)
                | Mutation::ConstValue(_)
                | Mutation::TriggerKind(_)
                | Mutation::TriggerSetting(_)
                | Mutation::TriggerSettingRespelled(_)
                | Mutation::WorkDir(_)
                | Mutation::EnvValue(_)
                | Mutation::EnvAdded(_)
                | Mutation::EnvRemoved(_)
                | Mutation::SandboxKey(_)
                | Mutation::StepReordered(_)
                | Mutation::StepDeleted(_)
                | Mutation::AgentTimeout(_)
                | Mutation::AgentWorkerKind(_)
                | Mutation::SkillAdded(_)
                | Mutation::SkillRemoved(_)
                | Mutation::SkillReordered(_) => self.expect(cfg),
            }
        }
    }
}

mod alphabet {
    //! Which [`Step`] variants the generator emits, as a **compile-time contract**.
    //!
    //! The generator's alphabet is the ceiling on what the properties can catch: a step
    //! shape it cannot build is a recursion `collect_reachable_refs` is never asked to
    //! make. Test counts decay silently; compile errors do not. So the alphabet is not a
    //! list kept in someone's head — it is [`classify`], below.
    //!
    //! ## The compile-time contract
    //!
    //! Every pattern in this module destructures **all** fields by name, and every `match`
    //! lists **all** variants. There is no `..` and no `_ =>` arm anywhere below. A new
    //! [`Step`] variant must therefore be classified here — as one the generator emits, or
    //! as one it deliberately leaves out, with the reason in a comment beside it — or the
    //! crate does not build. That compiler check is the whole point of the verbosity; do
    //! not "tidy" it away. (`afkd_config::semantic` holds the same contract over the same
    //! enum, for the same reason.)
    //!
    //! ### The exclusion rule
    //!
    //! A variant is **excluded** iff it neither names a shared resource nor carries a body
    //! — **and** is not needed as a carrier (`RunCmd` carries a const reference, `IsFile`
    //! is the `if` guard). Everything excluded sits in `collect_reachable_refs`'s "Leaves
    //! that name no shared resource" arm and has no `body` field, so it can neither widen
    //! nor narrow a service's reaching set; emitting it would only pad the config and
    //! dilute the sample.
    //!
    //! What the contract does **not** close: a new variant whose author writes an excluding
    //! arm and leaves it out of both `EMITTED` and the strategy passes silently. That is
    //! the blessed escape hatch — the compiler still forced the arm *and* the comment
    //! justifying it, and no boolean flag can tell a correct exclusion from a lazy one. A
    //! reviewer reading the comment can.

    use std::collections::BTreeSet;

    use afkd_config::{Config, Guard, Step};

    /// The config keywords `props::arb_step` can emit, as [`classify`] names them. Compared
    /// for **set equality** against a census of generated configs, so a variant weighted to
    /// zero and a variant emitted but unlisted both fail.
    pub(crate) const EMITTED: [&str; 10] = [
        "if",
        "in_env",
        "in_parallel",
        "in_sandbox",
        "in_worktree",
        "is_file",
        "run_agent",
        "run_cmd",
        "run_workflow",
        "times",
    ];

    /// The config keyword `step` is written with. Exhaustive over [`Step`]: this is the
    /// gate — see the module docs.
    fn classify(step: &Step) -> &'static str {
        match step {
            // Emitted: the three leaves that name a shared resource or carry a const…
            Step::RunAgent { name: _, over: _ } => "run_agent",
            Step::RunWorkflow { name: _ } => "run_workflow",
            Step::RunCmd {
                cmd: _,
                timeout: _,
                detached: _,
            } => "run_cmd",
            // …the guard leaf every generated `if` is built from…
            Step::IsFile { path: _ } => "is_file",
            // …and every body-bearing wrapper.
            Step::InSandbox { name: _, body: _ } => "in_sandbox",
            Step::If {
                guard: _,
                body: _,
                else_body: _,
            } => "if",
            Step::Repeat { times: _, body: _ } => "times",
            Step::InWorktree { rev: _, body: _ } => "in_worktree",
            Step::InParallel { body: _ } => "in_parallel",
            Step::InEnv {
                bindings: _,
                body: _,
            } => "in_env",

            // Excluded: leaves that name no shared resource and carry no body, so they can
            // neither widen nor narrow a reaching set. `is_file` is the only step of this
            // shape the generator emits, and only because an `if` needs a guard.
            Step::PathExists { path: _ } => "path_exists", // not semantic: a bare fs probe
            Step::IsDir { path: _ } => "is_dir",           // not semantic: a bare fs probe
            Step::DeleteFile { path: _, props: _ } => "delete_file", // not semantic: an fs effect
            // Not semantic either: a plugin name is a directory under the plugins root,
            // not a shared definition a reload closes over.
            Step::RunPlugin {
                name: _,
                verb: _,
                props: _,
                line: _,
            } => "run_plugin",
            Step::DeleteDir { path: _, props: _ } => "delete_dir", // not semantic: an fs effect
            Step::CreateDir { path: _, props: _ } => "create_dir", // not semantic: an fs effect
            Step::Sleep { dur: _ } => "sleep",                     // not semantic: a timed no-op
            Step::Break { line: _ } => "break", // not semantic: control flow only
            Step::Fail {
                reason: _,
                line: _,
                file: _,
            } => "fail", // not semantic: control flow only
            Step::AfkdQuit { line: _ } => "afkd_quit", // not semantic: daemon control
            Step::AfkdReload { line: _ } => "afkd_reload", // not semantic: daemon control
            // Daemon control too: the `queue` it names is a lane, not a shared definition
            // an effective def closes over, so it can neither widen nor narrow a
            // reaching set.
            Step::AfkdQueue {
                queue: _,
                parallelism: _,
                line: _,
            } => "afkd_queue",
            // The four `afkd_start`/`afkd_stop`/`afkd_restart`/`afkd_trigger` verbs are one
            // variant. Its `target` names a *service*, which is not a shared resource an
            // effective def closes over.
            Step::AfkdLifecycle {
                action: _,
                target: _,
                wait: _,
                timeout: _,
                line: _,
            } => "afkd_lifecycle",
            // Dead post-expansion: the loop pass leaves no `foreach` in a lowered
            // `Config`; the generator never emits one either. Classified for totality.
            Step::ForEach {
                vars: _,
                map: _,
                body: _,
                line: _,
            } => "foreach",
            // v2 code: no v1 config spells it, so the generator never emits one.
            Step::Code { code: _ } => "code",
        }
    }

    /// Every keyword reachable in `cfg`'s workflow and service bodies, guards included.
    pub(crate) fn census(cfg: &Config) -> BTreeSet<&'static str> {
        let mut out = BTreeSet::new();
        for wf in &cfg.workflows {
            census_steps(&wf.steps, &mut out);
        }
        for svc in &cfg.services {
            for body in svc.bodies() {
                census_steps(body, &mut out);
            }
        }
        out
    }

    /// Name each step and descend into every body and guard it carries. Exhaustive too, so
    /// a new body-bearing variant cannot be counted at the top level and silently skipped
    /// when nested.
    fn census_steps(steps: &[Step], out: &mut BTreeSet<&'static str>) {
        for step in steps {
            out.insert(classify(step));
            match step {
                Step::If {
                    guard,
                    body,
                    else_body,
                } => {
                    census_guard(guard, out);
                    census_steps(body, out);
                    census_steps(else_body, out);
                }
                Step::InSandbox { name: _, body }
                | Step::Repeat { times: _, body }
                | Step::InWorktree { rev: _, body }
                | Step::InEnv { bindings: _, body }
                | Step::InParallel { body }
                | Step::ForEach {
                    vars: _,
                    map: _,
                    body,
                    line: _,
                } => census_steps(body, out),
                Step::RunAgent { name: _, over: _ }
                | Step::RunWorkflow { name: _ }
                | Step::RunCmd {
                    cmd: _,
                    timeout: _,
                    detached: _,
                }
                | Step::PathExists { path: _ }
                | Step::IsFile { path: _ }
                | Step::IsDir { path: _ }
                | Step::DeleteFile { path: _, props: _ }
                | Step::DeleteDir { path: _, props: _ }
                | Step::CreateDir { path: _, props: _ }
                | Step::RunPlugin {
                    name: _,
                    verb: _,
                    props: _,
                    line: _,
                }
                | Step::Break { line: _ }
                | Step::AfkdQuit { line: _ }
                | Step::AfkdReload { line: _ }
                | Step::AfkdQueue {
                    queue: _,
                    parallelism: _,
                    line: _,
                }
                | Step::AfkdLifecycle {
                    action: _,
                    target: _,
                    wait: _,
                    timeout: _,
                    line: _,
                }
                | Step::Sleep { dur: _ }
                | Step::Fail {
                    reason: _,
                    line: _,
                    file: _,
                }
                // v2 code, which no v1 config holds.
                | Step::Code { code: _ } => {}
            }
        }
    }

    fn census_guard(guard: &Guard, out: &mut BTreeSet<&'static str>) {
        match guard {
            Guard::Cmd(step) => census_steps(std::slice::from_ref(step), out),
            Guard::Not(inner) => census_guard(inner, out),
            Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
                census_guard(lhs, out);
                census_guard(rhs, out);
            }
        }
    }
}

mod surface {
    //! Which model **fields** a [`Mutation`](super::gen::Mutation) can perturb, as a
    //! **compile-time contract**.
    //!
    //! [`alphabet`](super::alphabet) gates the generator's step *variants*; this gates the
    //! mutation alphabet's *fields*. It has to, for the same reason: P2 can only catch the
    //! drift an op knows how to introduce, so a semantic field no op moves is a false
    //! negative the property cannot see, however many cases it runs. Roughly half a
    //! service's semantic surface was once exactly that.
    //!
    //! ## The compile-time contract
    //!
    //! Every function below opens with a **full destructure** of its type — no `..` — and
    //! hands each binding to [`by`] (these ops perturb it) or [`excused`] (this is why none
    //! can). A new public field on [`Service`], [`Agent`], [`Sandbox`], [`Workflow`],
    //! [`Trigger`] or [`EnvBinding`] therefore fails the destructure (E0027) until it is
    //! given a `Mutation` op or explicitly excused. `#![deny(unused_variables)]` closes the
    //! other half: a field bound and then dropped on the floor is a hard error, and the only
    //! way past is `field: _` — the same visible, reviewable escape hatch `alphabet`'s module
    //! doc already blesses, since no boolean flag can tell a correct exclusion from a lazy
    //! one and a reviewer reading the reason can.
    //!
    //! `afkd_config::semantic` already carries this contract over the same types, for the
    //! neighbouring reason (a new field must be classified span-or-semantic; see its line-25
    //! module doc). It is not redone here. This module asks the *next* question of the same
    //! field: granted it is semantic, can the property move it?
    //!
    //! The table covers [`Config`]'s own top-level fields as well as each definition's:
    //! `runs_dir` is process-global and reached from no service block, yet it is part of
    //! every service's effective def (ADR-0028 amendment), so [`config`] destructures the
    //! root type under the same rule.
    //!
    //! One thing sits outside the table. `const_value` names no model field at all:
    //! [`Config`] has no `consts` — a const is substituted into its reference sites at load
    //! and then vanishes — so nothing here gates it, and
    //! `every_covered_field_names_a_drawn_op_or_a_reason` asserts it is the *only* such op.
    #![deny(unused_variables)]

    use afkd_config::{Agent, Config, EnvBinding, Sandbox, Service, Trigger, Workflow};

    use super::gen::ops;

    /// How one model field is covered.
    pub(crate) enum Cover {
        /// The named [`Mutation`](super::gen::Mutation) ops perturb it.
        By(&'static [&'static str]),
        /// No op perturbs it, for the stated reason.
        Excused(&'static str),
    }

    /// The field is perturbed by `ops`. Takes the binding so the destructure uses it.
    fn by<T>(_field: &T, ops: &'static [&'static str]) -> Cover {
        Cover::By(ops)
    }

    /// The field is deliberately not perturbed. `why` is the whole check a reviewer runs.
    fn excused<T>(_field: &T, why: &'static str) -> Cover {
        Cover::Excused(why)
    }

    const SPAN: &str = "a source span: `StripSpans` erases it before any comparison";

    pub(crate) fn service(svc: &Service) -> Vec<Cover> {
        let Service {
            name,
            line,
            root,
            trigger: trig,
            autostart,
            persist_runs,
            stop_on_error,
            env,
            sandbox,
            queue,
            init,
            on_trigger,
            cleanup,
            hooks,
            group,
            icon,
            description,
            pool,
        } = svc;
        let bodies = "the generator renders only `run`. `effective_def` walks `init`/`run`/\
             `cleanup` through one loop and snapshots the whole stripped `Service`, so an \
             `on_trigger` op drives the identical path; rendering three bodies per service \
             is a generator widening, and a card of its own";
        let mut out = vec![
            excused(
                name,
                "identity, not content: a renamed service is an add plus an orphan — the \
                 `adopted`/`orphaned` corner, never drift",
            ),
            excused(line, SPAN),
            by(root, &[ops::WORK_DIR]),
            by(autostart, &[ops::AUTOSTART]),
            by(persist_runs, &[ops::PERSIST_RUNS]),
            excused(
                stop_on_error,
                "the identical shape one field up: a service-level `bool` already driven end \
                 to end by `ops::AUTOSTART` / `ops::PERSIST_RUNS`, which cover the \
                 kept-not-zeroed bool axis this field shares. A `StopOnError` op would re-run \
                 that same stripped-config compare under a different field name, at the cost \
                 of a property-generator widening — a card of its own, like the `queue` row \
                 below",
            ),
            by(sandbox, &[ops::SANDBOX_KEY]),
            excused(
                queue,
                "the identical shape one field up: an `Option<String>` service-key name \
                 reference, already driven end to end by `ops::SANDBOX_KEY`. A `QueueKey` op \
                 would re-run that same stripped-config compare under a different field \
                 name, at the cost of a property-generator widening plus teaching the config \
                 renderer to emit a top-level declaration — a card of its own, like the \
                 `init`/`cleanup` body rows below",
            ),
            excused(
                group,
                "identity, not a drift axis: since ADR-0072 the group *is* the service's \
                 namespace, and the namespace is part of its qualified name — re-namespacing \
                 changes the name, so it is an add plus an orphan (the `adopted`/`orphaned` \
                 corner), never in-place drift, exactly like the `name` field above",
            ),
            excused(
                icon,
                "cosmetic, not identity: `StripSpans` zeroes it before comparison, so no op \
                 makes it a reconcile drift axis — an icon recolour rides the `wire_meta` \
                 `Changed` seam, not this stripped-config compare",
            ),
            excused(
                description,
                "cosmetic, not identity — the identical posture as `icon` one field up: \
                 `StripSpans` zeroes it before comparison, so no op makes it a reconcile \
                 drift axis. A re-worded service rides the `wire_meta` `Changed` seam, \
                 which is why editing a description never asks for a restart",
            ),
            excused(
                pool,
                "the identical shape two fields up: an `Option` on `Service` that is kept, \
                 not zeroed, already driven end to end by `ops::SANDBOX_KEY`. A `Pool` op \
                 would re-run that same stripped-config compare under a different field \
                 name, at the cost of teaching the property generator an `instances` \
                 spelling — a card of its own, exactly like the `queue` row above",
            ),
            by(
                on_trigger,
                &[ops::SERVICE_BODY, ops::STEP_REORDERED, ops::STEP_DELETED],
            ),
            excused(init, bodies),
            excused(cleanup, bodies),
            excused(
                hooks,
                "v2 trigger hook slots: no v1 config spells one, so the generator — which \
                 renders v1 — never emits one. `StripSpans` strips each hook body exactly as \
                 it strips `init`/`cleanup`, and `effective_def` walks them through the same \
                 `Service::bodies` loop",
            ),
        ];
        out.extend(trigger(trig));
        out.extend(env.iter().flat_map(env_binding));
        out
    }

    pub(crate) fn trigger(trig: &Trigger) -> Vec<Cover> {
        let Trigger {
            kind,
            line,
            settings,
        } = trig;
        vec![
            by(kind, &[ops::TRIGGER_KIND]),
            excused(line, SPAN),
            by(
                settings,
                &[ops::TRIGGER_SETTING, ops::TRIGGER_SETTING_RESPELLED],
            ),
        ]
    }

    pub(crate) fn env_binding(binding: &EnvBinding) -> Vec<Cover> {
        let EnvBinding { name, value, line } = binding;
        vec![
            by(name, &[ops::ENV_ADDED, ops::ENV_REMOVED]),
            by(value, &[ops::ENV_VALUE]),
            excused(line, SPAN),
        ]
    }

    pub(crate) fn agent(ag: &Agent) -> Vec<Cover> {
        let Agent {
            name,
            namespace,
            line,
            worker_kind,
            timeout,
            skills,
            settings,
            plugin_settings,
        } = ag;
        vec![
            excused(
                name,
                "identity, not content: a `run_agent` reaches it *by* that name, so a rename \
                 is an unknown-agent load error",
            ),
            excused(
                namespace,
                "identity, not content: a pure function of the kept `name` (ADR-0072 §1), \
                 kept beside it and never drift",
            ),
            excused(line, SPAN),
            by(worker_kind, &[ops::AGENT_WORKER_KIND]),
            by(timeout, &[ops::AGENT_TIMEOUT]),
            by(
                skills,
                &[ops::SKILL_ADDED, ops::SKILL_REMOVED, ops::SKILL_REORDERED],
            ),
            by(settings, &[ops::AGENT_SETTING]),
            excused(
                plugin_settings,
                "a v2 plugin agent's typed settings: no v1 config spells a plugin agent, so \
                 the generator — which renders v1 — never fills one. Lowering writes the \
                 same keys into `settings` too, so an edit to one is drift through it",
            ),
        ]
    }

    pub(crate) fn sandbox(sb: &Sandbox) -> Vec<Cover> {
        let Sandbox {
            name,
            namespace,
            line,
            file,
            policy,
            order,
        } = sb;
        vec![
            excused(
                name,
                "the definition's identity: a service reaches it *by* that name, and \
                 retargeting the reference is `sandbox_key`",
            ),
            excused(
                namespace,
                "identity, not content: a pure function of the kept `name` (ADR-0072 §1), \
                 kept beside it and never drift",
            ),
            excused(line, SPAN),
            excused(
                file,
                "a source span: `StripSpans for Sandbox` erases the defining file",
            ),
            excused(
                order,
                "a merged-order span: `StripSpans for Sandbox` zeroes it before any comparison",
            ),
            by(policy, &[ops::SANDBOX_POLICY]),
        ]
    }

    pub(crate) fn workflow(wf: &Workflow) -> Vec<Cover> {
        let Workflow {
            name,
            namespace,
            line,
            steps,
        } = wf;
        vec![
            excused(
                name,
                "identity, not content: a `run_workflow` reaches it *by* that name, so a \
                 rename is an unknown-workflow load error",
            ),
            excused(
                namespace,
                "identity, not content: a pure function of the kept `name` (ADR-0072 §1), \
                 kept beside it and never drift",
            ),
            excused(line, SPAN),
            by(steps, &[ops::WORKFLOW_BODY]),
        ]
    }

    /// [`Config`]'s own top-level fields — the process-globals no per-definition walk
    /// reaches, plus the four definition vectors the walk below does.
    pub(crate) fn config(cfg: &Config) -> Vec<Cover> {
        let Config {
            workflows,
            services,
            agents,
            sandboxes,
            queues,
            runs_dir,
            bind,
            top,
            keymap,
            plugins,
            companions,
        } = cfg;
        let walked = "a definition vector: walked element-wise by the per-kind covers below, \
             each of which destructures its own type";
        vec![
            excused(workflows, walked),
            excused(services, walked),
            excused(agents, walked),
            excused(sandboxes, walked),
            excused(
                queues,
                "a bodyless declaration carrying no property (ADR-0072/0073): there is \
                 nothing in a `queue NAME` to perturb, and the per-service *reference* to \
                 one is the `Service::queue` row's already-excused axis",
            ),
            by(runs_dir, &[ops::RUNS_DIR]),
            excused(
                bind,
                "the wiring layer's, not any service's: the socket host binds it once at \
                 startup and rebinding a live listener under attached sessions is a \
                 lifecycle change, so a `bind` edit earns a restart notice on reload rather \
                 than drift (ADR-0028 amendment) — the deliberate asymmetry with the \
                 `runs_dir` row above",
            ),
            excused(
                top,
                "the *client's* endpoint, not the daemon's: `afkd top` reads it at its own \
                 startup (ADR-0060), so no reload of the daemon's config can make it drift a \
                 service, exactly as the keymap below",
            ),
            excused(
                plugins,
                "an installed companion's own settings (ADR-0082 §1), not any service's: \
                 nothing here names a service, and the daemon that runs a companion \
                 reconciles it against its own lifecycle rather than a service's — so a \
                 `plugin` edit can never drift one",
            ),
            excused(
                companions,
                "a v2 config's installed companions and their settings (lang-v2 \
                 §16.1/§16.4), not any service's: nothing here names a service, and the \
                 daemon reconciles a companion against its own lifecycle rather than a \
                 service's — so an install or a `plugins/@scope/name.afkd` edit can never \
                 drift one, exactly as the `plugins` row above",
            ),
            excused(
                keymap,
                "the TUI's: a rebound key is semantic identity for the dashboard's key \
                 dispatch and its legends, and nothing a supervised service reads",
            ),
        ]
    }

    /// Every field of `cfg` itself, and of every definition in it. An empty `env`
    /// contributes no [`EnvBinding`] covers, so the fixture that walks this must declare one.
    pub(crate) fn of(cfg: &Config) -> Vec<Cover> {
        config(cfg)
            .into_iter()
            .chain(cfg.services.iter().flat_map(service))
            .chain(cfg.agents.iter().flat_map(agent))
            .chain(cfg.sandboxes.iter().flat_map(sandbox))
            .chain(cfg.workflows.iter().flat_map(workflow))
            .collect()
    }
}

mod style_axes {
    //! Which property each [`Style`] axis is asserted under, as a **compile-time contract**.
    //!
    //! P1 is two properties, because "a semantic no-op rewrite" is two things:
    //!
    //! - **P1a** (`props::formatting_only_rewrites_never_drift`) — the rewrite preserves
    //!   `semantically_eq`, so *both* halves are asserted: the two renderings mean the same
    //!   thing, and no service drifts. This is the *behavioural* half of the reload's
    //!   "Config unchanged" fast path — the fast path also asks for an empty wire-metadata
    //!   diff, and `duration_millis` is where the two halves come apart (a respelled
    //!   duration means the same and renders a different cadence cell).
    //! - **P1b** (`props::reordered_definitions_never_drift`) — the rewrite permutes a
    //!   `Config` definition vector, so the two sides are **not** semantically equal. Only
    //!   "no service drifts" may be asserted, because an effective def resolves each
    //!   dependency **by name**: position is not meaning.
    //!
    //! Getting an axis into the wrong bucket is how a property goes vacuous — P1a would
    //! fail on a genuine no-op, or P1b would silently accept a rewrite that P1a proves is
    //! stronger. So the assignment is not a comment: [`of`] destructures [`Style`] with no
    //! `..`, under `#![deny(unused_variables)]`, and hands every binding to [`preserving`]
    //! or [`reordering`] **with the reason**. A new axis does not compile until someone
    //! chooses. `props::each_style_axis_lands_in_the_property_it_is_assigned_to` then proves
    //! the choice is a fact rather than an opinion, and `props::axis_table_names_every_style_field`
    //! that no axis is assigned without being exercised. (This is the same contract
    //! [`super::alphabet`] holds over the step alphabet and [`super::surface`] over the
    //! model's fields, in the same house style.)
    //!
    //! **Only `rotate` reorders.** That is why [`Order`](super::gen::Order) and
    //! [`Files`](super::gen::Files) are P1a axes while [`Style::rotate`] is P1b's whole
    //! membership.
    #![deny(unused_variables)]

    use super::gen::Style;

    /// The property an axis is asserted under, with the reason it belongs there.
    #[derive(Debug, Clone, Copy)]
    pub(crate) enum Bucket {
        /// P1a: the axis preserves `semantically_eq`.
        Preserving(&'static str),
        /// P1b: the axis permutes a `Config` definition vector.
        Reordering(&'static str),
    }

    /// The axis preserves the config's meaning. Takes the binding, so the destructure uses it.
    fn preserving<T>(_axis: &T, why: &'static str) -> Bucket {
        Bucket::Preserving(why)
    }

    /// The axis moves a definition past another of its own kind. `why` is the whole check a
    /// reviewer runs.
    fn reordering<T>(_axis: &T, why: &'static str) -> Bucket {
        Bucket::Reordering(why)
    }

    /// Every [`Style`] axis, named and assigned. Exhaustive: this is the gate.
    pub(crate) fn of(st: &Style) -> Vec<(&'static str, Bucket)> {
        let Style {
            indent,
            semicolons,
            comments,
            blank_lines,
            inline_blocks,
            trailing_ws,
            crlf,
            const_form,
            order,
            files,
            duration_millis,
            env_reverse,
            rotate,
        } = st;
        let whitespace = "horizontal whitespace: the lexer skips it between tokens, and no \
             token spans a line";
        vec![
            ("indent", preserving(indent, whitespace)),
            (
                "semicolons",
                preserving(
                    semicolons,
                    "an optional separator: `;` and `\\n` both terminate a value-terminated \
                     statement, and neither reaches the model",
                ),
            ),
            (
                "comments",
                preserving(
                    comments,
                    "the lexer runs a `#` to the newline and emits no token for it — the \
                     card's headline false positive, since a comment moves every line below it",
                ),
            ),
            (
                "blank_lines",
                preserving(
                    blank_lines,
                    "a `Newline` between statements, not inside one",
                ),
            ),
            (
                "inline_blocks",
                preserving(
                    inline_blocks,
                    "block layout: a reflowed statement is the same statement, only its \
                     spans move",
                ),
            ),
            ("trailing_ws", preserving(trailing_ws, whitespace)),
            (
                "crlf",
                preserving(
                    crlf,
                    "a line ending: `\\r` folds into horizontal whitespace, so CRLF leaves \
                     the token stream identical",
                ),
            ),
            (
                "const_form",
                preserving(
                    const_form,
                    "a const is substituted into its reference sites at load and then \
                     vanishes — `Config` has no `consts` — so all three spellings splice the \
                     same atoms",
                ),
            ),
            (
                "order",
                preserving(
                    order,
                    "interleaving is **cross-kind**: `Config` holds one vector per kind, so \
                     a workflow moved past an agent permutes neither vector",
                ),
            ),
            (
                "files",
                preserving(
                    files,
                    "an `include` splices at its own position, so within-kind order survives \
                     the move; the defining file is a span `StripSpans for Sandbox` erases",
                ),
            ),
            (
                "duration_millis",
                preserving(
                    duration_millis,
                    "a duration written `<n>ms` is the same cadence as its compact spelling; \
                     the reload canonicalizes the provider-declared key before comparing, so \
                     `every 1m` and `every 60000ms` are the same trigger (ADR-0028 amendment)",
                ),
            ),
            (
                "env_reverse",
                preserving(
                    env_reverse,
                    "env binding order: the runtime resolves bindings through a name-keyed \
                     BTreeMap and a duplicate key is a load-time fault, so reordering distinct \
                     keys leaves the environment identical",
                ),
            ),
            (
                "rotate",
                reordering(
                    rotate,
                    "the one axis that moves a definition past another **of its own kind**, \
                     so `Config::{sandboxes,agents,workflows,services}` really do permute — \
                     while every service still resolves its dependencies by name, and drifts \
                     nothing",
                ),
            ),
        ]
    }
}

mod props {
    //! The proptest strategies over [`super::gen`], and the four properties P1a/P1b/P2/P3.

    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::sync::Arc;

    use proptest::prelude::*;
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    use super::alphabet::{census, EMITTED};
    use super::gen::{
        self, normalize, render, Comments, ConstForm, Files, GenAgent, GenConfig, GenLeaf,
        GenSandbox, GenService, GenStep, GenTrigger, Mutation, Order, Style,
    };
    use super::style_axes::{self, Bucket};
    use super::surface::{self, Cover};
    use super::{behaves_the_same, drift_between, drift_sets, load_files, load_src};
    use super::{reconcile, ConfigOfRecord, OrphanStash};
    use afkd_config::Config;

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

    /// A step tree: a leaf, or a wrapper holding one. `prop_recursive`'s depth is 4 — one
    /// level of margin over the depth ≥ 3 the alphabet must reach — over ~16 nodes with an
    /// expected branch of 2. Every wrapper carries equal weight, so none is starved.
    fn arb_step() -> impl Strategy<Value = GenStep> {
        arb_leaf()
            .prop_map(GenStep::Leaf)
            .prop_recursive(4, 16, 2, |inner| {
                let body = || prop::collection::vec(inner.clone(), 1..3);
                prop_oneof![
                    (IDX, body()).prop_map(|(sb, b)| GenStep::Sandboxed(sb, b)),
                    // The else-arm may be empty: both `Step::If` shapes are generated.
                    (body(), prop::collection::vec(inner.clone(), 0..2))
                        .prop_map(|(b, e)| GenStep::Guarded(b, e)),
                    body().prop_map(GenStep::InEnv),
                    body().prop_map(GenStep::InWorktree),
                    body().prop_map(GenStep::InParallel),
                    body().prop_map(GenStep::Repeat),
                ]
            })
    }

    fn arb_body() -> impl Strategy<Value = Vec<GenStep>> {
        prop::collection::vec(arb_step(), 1..4)
    }

    fn arb_trigger() -> impl Strategy<Value = GenTrigger> {
        // `respelled` is always `false`: only `Mutation::TriggerSettingRespelled` sets it, so
        // a respelling is a mutation the property introduces, never a generated starting shape.
        (0..gen::TRIGGERS.len(), 0..gen::TRIGGER_VALUES.len()).prop_map(|(kind, value)| {
            GenTrigger {
                kind,
                value,
                respelled: false,
            }
        })
    }

    fn arb_agent() -> impl Strategy<Value = GenAgent> {
        (
            0..gen::WORKER_KINDS.len(),
            0..gen::TIMEOUTS.len(),
            // Draw up to pool-many indices and let `normalize` clamp: dedup leaves 0..=4
            // distinct, `truncate(SKILLS.len() - 1)` bites on the all-four draw, and the
            // pad lifts a short draw to two. Emitted lists are 2..=3 long. A narrower draw
            // would pin every generated list at the pad's length, whatever the pool size.
            prop::collection::vec(0..gen::SKILLS.len(), 0..=gen::SKILLS.len()),
            word(),
            proptest::option::of(IDX),
        )
            .prop_map(
                |(worker_kind, timeout, skills, model, const_ref)| GenAgent {
                    worker_kind,
                    timeout,
                    // `normalize` sorts, dedups, pads to two, and leaves a pool index free.
                    skills,
                    model,
                    const_ref,
                },
            )
    }

    fn arb_service() -> impl Strategy<Value = GenService> {
        (
            0..gen::WORK_DIRS.len(),
            any::<bool>(),
            any::<bool>(),
            arb_trigger(),
            // The bindings' *values*; binding `k` is named `E<k>` at render, so uniqueness is
            // structural. `normalize` pushes one when the draw is empty.
            prop::collection::vec(word(), 0..3),
            proptest::option::of(IDX),
            arb_body(),
        )
            .prop_map(
                |(work_dir, autostart, persist_runs, trigger, env, sandbox_key, body)| GenService {
                    work_dir,
                    autostart,
                    persist_runs,
                    trigger,
                    env,
                    sandbox_key,
                    body,
                },
            )
    }

    fn arb_config() -> impl Strategy<Value = GenConfig> {
        (
            prop::collection::vec(word(), 1..4),
            // Two sandboxes at least: `sandbox_key`'s retarget needs somewhere else to point.
            prop::collection::vec(
                (0usize..3, proptest::option::of(IDX))
                    .prop_map(|(net, const_ref)| GenSandbox { net, const_ref }),
                2..4,
            ),
            prop::collection::vec(arb_agent(), 1..4),
            prop::collection::vec(arb_body(), 1..4),
            prop::collection::vec(arb_service(), 1..4),
            0..gen::RUNS_DIRS.len(),
        )
            .prop_map(
                |(consts, sandboxes, agents, workflows, services, runs_dir)| {
                    let mut cfg = GenConfig {
                        consts,
                        sandboxes,
                        agents,
                        workflows,
                        services,
                        runs_dir,
                    };
                    normalize(&mut cfg);
                    cfg
                },
            )
    }

    /// Load a rendered file set; `files[0]` is the root.
    fn load_rendered(files: &[(String, String)]) -> Config {
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(name, src)| (name.as_str(), src.as_str()))
            .collect();
        load_files(&borrowed)
    }

    /// A rendered file set as one diagnostic string. Only ever compared to another render
    /// of the same style, so the banners cancel; `assert_ne!` on it is "these two renderings
    /// differ", printed readably.
    fn render_src(cfg: &GenConfig, st: &Style) -> String {
        render(cfg, st)
            .iter()
            .map(|(name, src)| format!("--- {name}\n{src}"))
            .collect()
    }

    /// Every axis of [`Style`], `rotate` included — so P2 crosses each of them with every
    /// mutation. P1a and P1b narrow it (see [`arb_preserving_style`] / [`arb_reordering_style`]).
    ///
    /// Two nested tuples: proptest implements `Strategy` for tuples of at most 10 elements,
    /// and `Style` has 14 fields.
    fn arb_style() -> impl Strategy<Value = Style> {
        let comments = prop_oneof![
            Just(Comments::None),
            Just(Comments::Above),
            Just(Comments::Banner),
            Just(Comments::Trailing),
        ];
        let const_form = prop_oneof![
            Just(ConstForm::Braced),
            Just(ConstForm::Bare),
            Just(ConstForm::Inlined),
        ];
        let order = prop_oneof![Just(Order::Source), Just(Order::Interleaved)];
        let files = prop_oneof![Just(Files::Single), Just(Files::Split)];
        (
            (
                0usize..4,
                any::<bool>(),
                comments,
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
            ),
            (
                any::<bool>(),
                const_form,
                order,
                files,
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
            ),
        )
            .prop_map(
                |(
                    (indent, semicolons, comments, blank_lines, inline_blocks, trailing_ws),
                    (crlf, const_form, order, files, duration_millis, env_reverse, rotate),
                )| Style {
                    indent,
                    semicolons,
                    comments,
                    blank_lines,
                    inline_blocks,
                    trailing_ws,
                    crlf,
                    const_form,
                    order,
                    files,
                    duration_millis,
                    env_reverse,
                    rotate,
                },
            )
    }

    /// The twelve axes [`super::style_axes`] calls `Preserving`: every rewrite that leaves
    /// the config behaving the same (equal outright, or equal once the schema canonicalizes
    /// the `duration_millis` axis's respelled durations).
    fn arb_preserving_style() -> impl Strategy<Value = Style> {
        arb_style().prop_map(|st| Style {
            rotate: false,
            ..st
        })
    }

    /// The one axis [`super::style_axes`] calls `Reordering`, crossed with all twelve others:
    /// each definition group rotated left by one.
    fn arb_reordering_style() -> impl Strategy<Value = Style> {
        arb_style().prop_map(|st| Style { rotate: true, ..st })
    }

    /// Drawn off [`Mutation::all_ops`] rather than a `prop_oneof!` of 23 arms: **uniform** by
    /// construction rather than by a weighting nobody rechecks, and no arm can be forgotten.
    ///
    /// Uniform gives `E[draws per op] = cases / OPS.len()` — **≈44 draws per op** at the
    /// repo-wide `DEFAULT_PROPTEST_CASES` of 1024 (`1024 / 23`, integer division), an
    /// expectation each run varies around, not a per-run count.
    fn arb_mutation() -> impl Strategy<Value = Mutation> {
        (0..gen::OPS.len(), IDX).prop_map(|(op, i)| Mutation::all_ops(i).swap_remove(op))
    }

    /// The fixture the deterministic style tests render.
    ///
    /// "Every construct" is meant literally: all six wrappers appear, mixed and nested
    /// three deep, both `if` shapes are present (with and without an `else`), the two
    /// workflows call each other in a cycle, and every semantic field a [`Mutation`] can
    /// perturb is written out — a `fswatch` trigger beside an `interval` one, `autostart false`
    /// beside the default, a two-binding `env` block, a skills list, a non-default
    /// `timeout`/`worker` kind, and the top-level `runs_dir` directive.
    ///
    /// It also pins the three const-reference **sites**, one each, so no value of
    /// [`ConstForm`] renders identically to another: an agent's `model` (the one site a bare
    /// `@C1` is legal at), a sandbox's `read_only`, and a `run_cmd`'s text.
    fn rich_config() -> GenConfig {
        let cmd = |text: &str, const_ref| {
            GenStep::Leaf(GenLeaf::Cmd {
                text: text.into(),
                const_ref,
            })
        };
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
                    worker_kind: 0,
                    timeout: 0,
                    // Invariant 3's two..=three, written out rather than left to
                    // `normalize`'s repair: the deterministic style tests assert a value
                    // someone chose.
                    skills: vec![0, 1],
                    model: "opus".into(),
                    const_ref: None,
                },
                GenAgent {
                    // The pool's last entry, `test-worker`: an UNREGISTERED kind, so this
                    // fixture keeps pinning that the core stores the token opaquely
                    // (ADR-0006 §5) rather than only exercising the registered ones.
                    worker_kind: 2,
                    timeout: 2,
                    skills: vec![0, 1, 2],
                    model: "unused".into(),
                    const_ref: Some(1),
                },
            ],
            workflows: vec![
                vec![
                    GenStep::Leaf(GenLeaf::Workflow(1)),
                    // in_sandbox / in_parallel / times, three deep.
                    GenStep::Sandboxed(
                        0,
                        vec![GenStep::InParallel(vec![GenStep::Repeat(vec![
                            GenStep::Leaf(GenLeaf::Agent(0)),
                        ])])],
                    ),
                ],
                vec![
                    // `wf1 → wf0` closes the cycle, under two more wrappers.
                    GenStep::InWorktree(vec![GenStep::InEnv(vec![GenStep::Leaf(
                        GenLeaf::Workflow(0),
                    )])]),
                    // An `if` with a populated else-arm; the else-arm nests further.
                    GenStep::Guarded(
                        vec![cmd("deep", Some(0))],
                        vec![GenStep::Repeat(vec![GenStep::InEnv(vec![cmd(
                            "els", None,
                        )])])],
                    ),
                ],
            ],
            services: vec![
                GenService {
                    work_dir: 0,
                    autostart: true,
                    persist_runs: true,
                    trigger: GenTrigger {
                        kind: 0,
                        value: 0,
                        respelled: false,
                    },
                    env: vec!["v0".into(), "v1".into()],
                    sandbox_key: Some(1),
                    body: vec![GenStep::Leaf(GenLeaf::Workflow(0))],
                },
                GenService {
                    work_dir: 2,
                    autostart: false,
                    persist_runs: false,
                    trigger: GenTrigger {
                        kind: 1,
                        value: 2,
                        respelled: false,
                    },
                    // `normalize` pushes the mandatory binding.
                    env: vec![],
                    sandbox_key: None,
                    body: vec![
                        // An `if` with an empty else-arm: the other `Step::If` shape.
                        GenStep::Guarded(vec![GenStep::Leaf(GenLeaf::Agent(1))], vec![]),
                        GenStep::Sandboxed(1, vec![cmd("x", Some(1))]),
                    ],
                },
            ],
            // Not `RUNS_DIRS[0]`: the process-global is written out at a non-default index,
            // like the `work_dir`/`timeout` choices above, so the style tests render a value
            // someone chose.
            runs_dir: 1,
        };
        normalize(&mut cfg);
        cfg
    }

    /// The generator is the largest new surface here, and a renderer bug would make the
    /// properties pass vacuously (or fail for the wrong reason). Pin it deterministically:
    /// [`rich_config`] must load under **every** combination of the twelve `Preserving`
    /// axes, and all 24 576 must describe the same config.
    ///
    /// `rotate` is excluded — it is the one axis that does *not* preserve the config, and
    /// `a_reordering_style_permutes_the_definition_vectors` is its deterministic anchor.
    /// The other twelve are crossed exhaustively rather than sampled, because the
    /// interactions are where a renderer breaks: a trailing comment inside an inline block,
    /// a CRLF ending on a line the trailing-whitespace pass just extended, a bare `@C1`
    /// spliced into a `model` that a split file no longer holds, a duration written `<n>ms`
    /// in a block a split file moved.
    #[test]
    fn every_style_combination_renders_the_same_loadable_config() {
        let cfg = rich_config();

        const COMMENTS: [Comments; 4] = [
            Comments::None,
            Comments::Above,
            Comments::Banner,
            Comments::Trailing,
        ];
        const CONST_FORMS: [ConstForm; 3] =
            [ConstForm::Braced, ConstForm::Bare, ConstForm::Inlined];
        const ORDERS: [Order; 2] = [Order::Source, Order::Interleaved];
        const FILES: [Files; 2] = [Files::Single, Files::Split];

        // A mixed-radix decode over the twelve axes: 4·2·4·2·2·2·2·3·2·2·2·2 = 24 576, and
        // the map is a bijection, so every combination appears exactly once.
        let styles: Vec<Style> = (0..24_576usize)
            .map(|n| {
                let mut rest = n;
                let mut take = |radix: usize| {
                    let digit = rest % radix;
                    rest /= radix;
                    digit
                };
                Style {
                    indent: take(4),
                    semicolons: take(2) == 1,
                    comments: COMMENTS[take(4)],
                    blank_lines: take(2) == 1,
                    inline_blocks: take(2) == 1,
                    trailing_ws: take(2) == 1,
                    crlf: take(2) == 1,
                    const_form: CONST_FORMS[take(3)],
                    order: ORDERS[take(2)],
                    files: FILES[take(2)],
                    duration_millis: take(2) == 1,
                    env_reverse: take(2) == 1,
                    rotate: false,
                }
            })
            .collect();

        let first = load_rendered(&render(&cfg, &styles[0]));
        for style in &styles {
            let files = render(&cfg, style);
            let loaded = load_rendered(&files);
            assert!(
                // `behaves_the_same`, not `semantically_eq`: the `duration_millis` axis
                // respells the opaque `every`/`debounce` scalar, equal only once the schema
                // canonicalizes the declared duration key.
                behaves_the_same(&first, &loaded),
                "style {style:?} rendered a different config:\n{}",
                render_src(&cfg, style)
            );
            assert_eq!(files.len(), if style.files == Files::Split { 3 } else { 1 });
        }
        // And the fixture really does exercise the generator: two services, one confined by
        // the service-level key; the first reaches both workflows through the cycle, and
        // every wrapper kind and every emitted keyword is present.
        assert_eq!(first.services.len(), 2);
        assert_eq!(first.services[0].sandbox.as_deref(), Some("sb1"));
        // Every new semantic field survived the round trip, under all 64 styles.
        assert_eq!(first.services[0].root, std::path::Path::new("/w0"));
        assert_eq!(first.services[0].env.len(), 2);
        assert_eq!(first.services[0].trigger.kind, "interval");
        assert!(first.services[0].autostart);
        assert_eq!(first.services[1].trigger.kind, "fswatch");
        assert_eq!(first.services[1].env.len(), 1);
        assert!(!first.services[1].autostart);
        assert_eq!(first.agents[0].skills, ["sk0", "sk1"]);
        assert_eq!(first.agents[1].worker_kind, "test-worker");
        assert_eq!(first.agents[1].timeout, std::time::Duration::from_secs(180));
        assert_eq!(first.agents[1].skills, ["sk0", "sk1", "sk2"]);
        assert_eq!(gen::reach_of(&cfg, 0).workflows.len(), 2);
        assert!(gen::has_workflow_cycle(&cfg));
        assert_eq!(census(&first), EMITTED.iter().copied().collect());
        let mut kinds: Vec<&str> = gen::chains(&cfg).concat();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(
            kinds,
            [
                "if",
                "in_env",
                "in_parallel",
                "in_sandbox",
                "in_worktree",
                "times"
            ]
        );
    }

    /// `n` configs drawn from [`arb_config`] through a **fixed** seed. The tests below are
    /// coverage assertions over what the strategy actually reaches, and a flaky coverage
    /// assertion is worse than none.
    fn samples(n: usize) -> Vec<GenConfig> {
        let mut runner = TestRunner::deterministic();
        let strategy = arb_config();
        (0..n)
            .map(|_| strategy.new_tree(&mut runner).unwrap().current())
            .collect()
    }

    /// **Acceptance: the alphabet nests.** An exhaustive match proves the generator *can*
    /// name every wrapper; this proves the strategy actually builds them, mixed and deep.
    #[test]
    fn generated_step_trees_nest_mixed_wrappers_three_deep() {
        let chains: Vec<Vec<&str>> = samples(1024).iter().flat_map(gen::chains).collect();

        assert!(
            chains
                .iter()
                .any(|c| c.len() >= 3 && c.iter().collect::<BTreeSet<_>>().len() >= 2),
            "no generated step tree nests three wrappers deep with two distinct kinds"
        );
        let kinds: BTreeSet<&str> = chains.concat().into_iter().collect();
        for kind in [
            "if",
            "in_env",
            "in_parallel",
            "in_sandbox",
            "in_worktree",
            "times",
        ] {
            assert!(kinds.contains(kind), "the generator never emitted `{kind}`");
        }
    }

    /// **`Files::Split` is not vacuous on a generated config.** `gen::split_files` falls back
    /// to a single file rather than emit an empty `include`, and a generated config that took
    /// that branch would render the `files` axis a no-op — P1a would pass over it having
    /// proved nothing. It cannot: `normalize` leaves two sandboxes and the strategy draws at
    /// least one const, agent, workflow and service, so every sample has ≥ 6 definitions and
    /// three non-empty chunks. Pinned here rather than reasoned about in a comment.
    #[test]
    fn every_generated_config_really_splits_across_files() {
        let style = Style {
            files: Files::Split,
            ..plain()
        };
        for cfg in samples(64) {
            let files = render(&cfg, &style);
            assert_eq!(files.len(), 3, "a generated config stayed in one file");
            assert!(
                files.iter().all(|(_, src)| !src.is_empty()),
                "`Files::Split` emitted an empty include"
            );
        }
    }

    /// **Acceptance: invariant 3's shape is what its doc claims.** `gen::normalize` promises
    /// every agent two..=`SKILLS.len() - 1` skills, and three ops lean on it: `skill_added`
    /// needs a free pool index, `skill_removed` a skill to drop, `skill_reordered` two
    /// distinct entries to swap. `every_mutation_op_actually_edits_the_config` proves those
    /// three are total; this proves the *range* is not degenerate, which is the claim the
    /// pool size and `arb_agent`'s draw were widened to make true.
    ///
    /// Both ends must occur. A list pinned at the pad's length of two would leave
    /// `truncate(SKILLS.len() - 1)` dead code and `skill_reordered` a `swap` that has only
    /// ever run on a two-element list — a *reverse*, never shown to be a reorder.
    #[test]
    fn generated_agents_carry_two_or_three_skills() {
        let lengths: BTreeSet<usize> = samples(64)
            .iter()
            .flat_map(|cfg| cfg.agents.iter().map(|ag| ag.skills.len()))
            .collect();
        assert_eq!(
            lengths,
            (2..gen::SKILLS.len()).collect(),
            "invariant 3 must emit both a two- and a three-skill agent, and nothing else"
        );
    }

    /// **Acceptance: the call graph loops, and the oracle survives it.** `reach_of` is
    /// called on every sample here (and on every case of P2); a walk that did not terminate
    /// on a cycle would hang the suite rather than fail it, which is why the `insert` guards
    /// in `gen::walk_leaf` / `gen::add_sandbox` carry the proof in a comment.
    ///
    /// If a diamond ever misses at this sample size, raise `n` — never weaken the predicate.
    #[test]
    fn generated_workflow_graphs_contain_cycles_and_diamonds() {
        let cfgs = samples(1024);
        for cfg in &cfgs {
            for si in 0..cfg.services.len() {
                gen::reach_of(cfg, si);
            }
        }
        assert!(
            cfgs.iter().any(gen::has_workflow_cycle),
            "the generator never emitted a workflow cycle"
        );
        assert!(
            cfgs.iter().any(gen::has_workflow_diamond),
            "the generator never emitted a workflow diamond (`wf<i> → wf<k> ← wf<j>`)"
        );
    }

    /// **Acceptance: every emitted `Step` variant is reachable.** `alphabet::classify`'s
    /// exhaustive match proves a new variant cannot be *forgotten*; it cannot prove the
    /// strategy gives one a non-zero weight. This does: render a sample, load it, and census
    /// the keywords that survived the round trip.
    ///
    /// Set equality, so it fails in both directions — a variant `EMITTED` claims but the
    /// strategy never draws, and a variant the generator emits without listing it.
    ///
    /// The `Step` variants deliberately **left out** are `PathExists`, `IsDir`,
    /// `DeleteFile`, `DeleteDir`, `CreateDir`, `Break`, `AfkdQuit`, `AfkdReload`,
    /// `AfkdQueue`, `AfkdLifecycle`, `Sleep` and `Fail`: each neither names a shared
    /// resource nor carries a body, so it can neither widen nor narrow a service's
    /// reaching set (see the exclusion rule in [`super::alphabet`]). `ForEach` is left out
    /// for a different reason — a lowered `Config` never holds one.
    #[test]
    fn the_generator_reaches_every_step_variant_it_emits() {
        let style = plain();
        let seen: BTreeSet<&str> = samples(256)
            .iter()
            .flat_map(|cfg| census(&load_rendered(&render(cfg, &style))))
            .collect();
        assert_eq!(seen, EMITTED.iter().copied().collect());
    }

    /// The baseline every deterministic test renders against: one file, no comments,
    /// source order, braced consts. Any one style suffices as a baseline — the
    /// 24 576-combination test above is what proves the others agree with it — and every
    /// axis's non-baseline values are the table in [`axis_variants`].
    fn plain() -> Style {
        Style {
            indent: 2,
            semicolons: false,
            comments: Comments::None,
            blank_lines: false,
            inline_blocks: false,
            trailing_ws: false,
            crlf: false,
            const_form: ConstForm::Braced,
            order: Order::Source,
            files: Files::Single,
            duration_millis: false,
            env_reverse: false,
            rotate: false,
        }
    }

    /// Every **non-baseline** value of every [`Style`] axis, against [`plain`]. The single
    /// table `each_style_axis_lands_in_the_property_it_is_assigned_to` walks and
    /// `axis_table_names_every_style_field` checks against [`super::style_axes`].
    fn axis_variants() -> Vec<(&'static str, Vec<Style>)> {
        let p = plain();
        vec![
            (
                "indent",
                vec![
                    Style { indent: 0, ..p },
                    Style { indent: 1, ..p },
                    Style { indent: 3, ..p },
                ],
            ),
            (
                "semicolons",
                vec![Style {
                    semicolons: true,
                    ..p
                }],
            ),
            (
                "comments",
                vec![
                    Style {
                        comments: Comments::Above,
                        ..p
                    },
                    Style {
                        comments: Comments::Banner,
                        ..p
                    },
                    Style {
                        comments: Comments::Trailing,
                        ..p
                    },
                ],
            ),
            (
                "blank_lines",
                vec![Style {
                    blank_lines: true,
                    ..p
                }],
            ),
            (
                "inline_blocks",
                vec![Style {
                    inline_blocks: true,
                    ..p
                }],
            ),
            (
                "trailing_ws",
                vec![Style {
                    trailing_ws: true,
                    ..p
                }],
            ),
            ("crlf", vec![Style { crlf: true, ..p }]),
            (
                "const_form",
                vec![
                    Style {
                        const_form: ConstForm::Bare,
                        ..p
                    },
                    Style {
                        const_form: ConstForm::Inlined,
                        ..p
                    },
                ],
            ),
            (
                "order",
                vec![Style {
                    order: Order::Interleaved,
                    ..p
                }],
            ),
            (
                "files",
                vec![Style {
                    files: Files::Split,
                    ..p
                }],
            ),
            (
                "duration_millis",
                vec![Style {
                    duration_millis: true,
                    ..p
                }],
            ),
            (
                "env_reverse",
                vec![Style {
                    env_reverse: true,
                    ..p
                }],
            ),
            ("rotate", vec![Style { rotate: true, ..p }]),
        ]
    }

    /// **Acceptance: every style axis is assigned to P1a or P1b, and the assignment is a
    /// fact.** [`super::style_axes`]'s destructure is the assignment, and the compiler is
    /// what forces it to exist. This is what proves it *correct*: for every non-baseline
    /// value of every axis, render [`rich_config`] twice, and assert the axis really behaves
    /// the way its bucket claims — a `Preserving` axis leaves the config semantically equal,
    /// a `Reordering` one does not, and neither drifts a service.
    ///
    /// This is the test that would have caught the comment this change came to fix: the tree
    /// used to claim that reordering definitions "reorders the definition *vectors*, so the
    /// whole `Config` is not semantically equal" about a fixture whose definitions were one
    /// per kind, where it reorders nothing.
    #[test]
    fn each_style_axis_lands_in_the_property_it_is_assigned_to() {
        let cfg = rich_config();
        // `ConstForm::Bare` has exactly one legal site, and no config that draws no agent
        // const reference renders it differently from `Braced`.
        assert!(
            cfg.agents.iter().any(|ag| ag.const_ref.is_some()),
            "the fixture must pin an agent const reference, or `const_form` is vacuous"
        );

        let buckets: BTreeMap<&str, Bucket> = style_axes::of(&plain()).into_iter().collect();
        let base_src = render_src(&cfg, &plain());
        let base = load_rendered(&render(&cfg, &plain()));

        for (axis, styles) in axis_variants() {
            for st in styles {
                let src = render_src(&cfg, &st);
                assert_ne!(
                    base_src, src,
                    "`{axis}` = {st:?} rendered an identical source"
                );
                let loaded = load_rendered(&render(&cfg, &st));
                assert_eq!(
                    drift_between(&base, &loaded),
                    Vec::<String>::new(),
                    "`{axis}` = {st:?} is a semantic no-op, yet drifted a service:\n{src}"
                );
                // The reload's real notion of equality: `duration_millis` rewrites an opaque
                // trigger scalar that is span-equal only after the schema canonicalizes it.
                let eq = behaves_the_same(&base, &loaded);
                match buckets[axis] {
                    Bucket::Preserving(_) => {
                        assert!(eq, "`{axis}` is P1a, but changed the config:\n{src}")
                    }
                    Bucket::Reordering(_) => assert!(
                        !eq,
                        "`{axis}` is P1b, but left the config semantically equal — P1a is the \
                         stronger property it belongs in:\n{src}"
                    ),
                }
            }
        }
    }

    /// **Acceptance: no axis is assigned but never exercised.** Set equality between
    /// [`super::style_axes`]'s covers and [`axis_variants`]'s table, so a new `Style` field
    /// cannot satisfy the compiler and then sit unproven — the same guard
    /// `every_covered_field_names_a_drawn_op_or_a_reason` runs over `super::surface`.
    ///
    /// It also pins P1b's *membership*, which is what makes `arb_reordering_style`'s single
    /// `rotate: true` the right strategy: exactly one axis reorders.
    #[test]
    fn axis_table_names_every_style_field() {
        let assigned = style_axes::of(&plain());
        let covered: BTreeSet<&str> = assigned.iter().map(|(name, _)| *name).collect();
        let exercised: BTreeSet<&str> = axis_variants().iter().map(|(name, _)| *name).collect();
        assert_eq!(covered, exercised);

        for (name, bucket) in &assigned {
            let why = match bucket {
                Bucket::Preserving(why) | Bucket::Reordering(why) => why,
            };
            assert!(
                !why.is_empty(),
                "`{name}` must state why it lands where it does"
            );
        }
        let reordering: Vec<&str> = assigned
            .iter()
            .filter(|(_, b)| matches!(b, Bucket::Reordering(_)))
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(
            reordering,
            ["rotate"],
            "P1b is `rotate` alone; every other axis preserves the config"
        );
    }

    /// **Acceptance: every style axis is drawn.** `style_axes`'s destructure proves an axis
    /// cannot be *forgotten*; it cannot prove [`arb_style`] gives one a non-zero weight. This
    /// does, exactly as `every_mutation_op_is_drawn` does for the mutation alphabet: without
    /// it, an axis weighted to zero passes silently and the whole widening is theatre.
    #[test]
    fn every_style_axis_is_drawn() {
        let mut runner = TestRunner::deterministic();
        let strategy = arb_style();
        let styles: Vec<Style> = (0..crate::DEFAULT_PROPTEST_CASES)
            .map(|_| strategy.new_tree(&mut runner).unwrap().current())
            .collect();
        let drawn = |what: &str, seen: bool| assert!(seen, "`arb_style` never drew {what}");

        for indent in 0..4 {
            drawn(
                &format!("indent {indent}"),
                styles.iter().any(|s| s.indent == indent),
            );
        }
        /// One of [`Style`]'s boolean axes, named, so a failure says which.
        type Flag = (&'static str, fn(&Style) -> bool);
        let flags: [Flag; 8] = [
            ("semicolons", |s| s.semicolons),
            ("blank_lines", |s| s.blank_lines),
            ("inline_blocks", |s| s.inline_blocks),
            ("trailing_ws", |s| s.trailing_ws),
            ("crlf", |s| s.crlf),
            ("duration_millis", |s| s.duration_millis),
            ("env_reverse", |s| s.env_reverse),
            ("rotate", |s| s.rotate),
        ];
        for (name, read) in flags {
            for value in [false, true] {
                drawn(
                    &format!("{name} = {value}"),
                    styles.iter().any(|s| read(s) == value),
                );
            }
        }
        for c in [
            Comments::None,
            Comments::Above,
            Comments::Banner,
            Comments::Trailing,
        ] {
            drawn(
                &format!("{c:?} comments"),
                styles.iter().any(|s| s.comments == c),
            );
        }
        for f in [ConstForm::Braced, ConstForm::Bare, ConstForm::Inlined] {
            drawn(
                &format!("{f:?} consts"),
                styles.iter().any(|s| s.const_form == f),
            );
        }
        for o in [Order::Source, Order::Interleaved] {
            drawn(&format!("{o:?} order"), styles.iter().any(|s| s.order == o));
        }
        for f in [Files::Single, Files::Split] {
            drawn(&format!("{f:?} files"), styles.iter().any(|s| s.files == f));
        }
    }

    /// **P1b's deterministic anchor.** A rotating style permutes `Config`'s definition
    /// vectors — really permutes them, so `behaves_the_same` is *false* and P1b may not
    /// assert it — while every service still resolves its dependencies by name and drifts
    /// nothing. `normalize`'s two-sandbox invariant is what makes the permutation certain.
    #[test]
    fn a_reordering_style_permutes_the_definition_vectors() {
        let cfg = rich_config();
        let base = load_rendered(&render(&cfg, &plain()));
        let rotated = load_rendered(&render(
            &cfg,
            &Style {
                rotate: true,
                ..plain()
            },
        ));

        assert_eq!(base.sandboxes[0].name, "sb0");
        assert_eq!(rotated.sandboxes[0].name, "sb1");
        assert!(
            !behaves_the_same(&base, &rotated),
            "a rotated config must not be equal — that is what splits P1"
        );
        assert_eq!(drift_between(&base, &rotated), Vec::<String>::new());
    }

    /// **Acceptance: every mutation op is drawn — and none is starved.** `Mutation::name`'s
    /// exhaustive match proves a new op cannot be *forgotten*; it cannot prove `arb_mutation`
    /// gives one a non-zero weight. This does, exactly as
    /// `the_generator_reaches_every_step_variant_it_emits` does for the step alphabet.
    ///
    /// Set equality first, so it fails in both directions — an op `gen::OPS` claims but the
    /// strategy never draws, and an op drawn without being listed.
    ///
    /// Then the *distribution*, because set equality alone would pass on an op drawn once in
    /// 1024. The ≈44 written on `gen::OPS` and `arb_mutation` is only the truth if the draw is
    /// uniform, so no op may fall below half the expected count or rise above double it. The
    /// band is wide on purpose: the exact counts (36…54 today) belong to
    /// `TestRunner::deterministic`'s seed, while "no op is starved or hogged" is the property
    /// that backs the number. Widening `OPS` re-centres the band *and* shifts those counts —
    /// they are measured, never extrapolated from the new divisor.
    #[test]
    fn every_mutation_op_is_drawn() {
        let mut runner = TestRunner::deterministic();
        let strategy = arb_mutation();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for _ in 0..crate::DEFAULT_PROPTEST_CASES {
            let op = strategy.new_tree(&mut runner).unwrap().current();
            *counts.entry(op.name()).or_default() += 1;
        }
        let drawn: BTreeSet<&str> = counts.keys().copied().collect();
        assert_eq!(drawn, gen::OPS.iter().copied().collect());

        let expected = crate::DEFAULT_PROPTEST_CASES as usize / gen::OPS.len();
        for (op, count) in &counts {
            assert!(
                (expected / 2..=expected * 2).contains(count),
                "`{op}` was drawn {count} times, not ≈{expected}: the draw is not uniform"
            );
        }
    }

    /// **Acceptance: the draws-per-op number is the truth.** `gen::OPS` and `Mutation::all_ops`
    /// must agree (`arb_mutation` indexes one by the other), and the ≈44 written on both
    /// `gen::OPS` and `arb_mutation` must be what the configured case count actually yields.
    ///
    /// `proptest_config()` is read rather than the constant, so a module-local `cases:` bump
    /// would have to update the comment too. `PROPTEST_CASES` does not enter here: the
    /// environment is applied later, by `contextualize_config`.
    #[test]
    fn draws_per_op_matches_the_configured_case_count() {
        let named: Vec<&str> = Mutation::all_ops(0).iter().map(Mutation::name).collect();
        assert_eq!(
            named,
            gen::OPS,
            "`all_ops` must list every op, in `OPS` order"
        );
        assert_eq!(gen::OPS.len(), 23);
        assert_eq!(proptest_config().cases as usize / gen::OPS.len(), 44);
    }

    /// **Acceptance: no op silently no-ops.** `Mutation::apply`'s contract is that *every* arm
    /// changes the node, and three of the newer ops are one invariant away from degenerating:
    /// `step_reordered`'s `swap` is a no-op on two identical adjacent steps, `skill_added`'s
    /// "smallest absent pool index" is a no-op on a full list, and `skill_reordered`'s
    /// `swap(0, 1)` is a no-op on a list shorter than two. `gen::normalize`'s tail-step and
    /// skills invariants are what make them total; this proves the invariants hold on the
    /// graphs the generator actually builds, rather than asserting them in a comment.
    ///
    /// The second assertion is the stronger one, and it splits three ways.
    ///
    /// `const_value` is exempt **by name**: its effect on the model is *conditional on a
    /// reference existing*. `Config` has no `consts` field — a const is substituted into its
    /// reference sites at load and then vanishes — while `arb_config` draws consts and
    /// references independently, so it readily yields an unreferenced one, whose mutation
    /// loads to a semantically identical config.
    ///
    /// `skill_reordered` **inverts** it rather than being exempted: skill order is not
    /// semantic (ADR-0017 §3), so the mutated source must load to a semantically *identical*
    /// config. Paired with the `assert_ne!` above — different bytes, same meaning — that is
    /// step 7/8's thesis, asserted on the mutation alphabet rather than on one fixture.
    ///
    /// Every other op edits a service, agent, workflow or sandbox **definition**, which
    /// survives into `Config` whether or not anything reaches it, so every other op is
    /// unconditional.
    ///
    /// Note what this is *not*. An op whose `expect` is empty is not a vacuous property:
    /// `sandbox_policy` on a sandbox no service reaches must drift **nothing**, and P2
    /// asserting that is the Axis-4 half of the same row.
    #[test]
    fn every_mutation_op_actually_edits_the_config() {
        let style = plain();
        for cfg in samples(8) {
            let src = render_src(&cfg, &style);
            let loaded = load_rendered(&render(&cfg, &style));
            for target in 0..3 {
                for mut op in Mutation::all_ops(target) {
                    op.normalize(&cfg);
                    let mutated = op.apply(&cfg);
                    let edited = render_src(&mutated, &style);
                    let name = op.name();
                    assert_ne!(src, edited, "`{name}` rendered an identical config");

                    // …and the mutated source still loads. Compared with `behaves_the_same`,
                    // the reload's real notion of equality: it is what makes the respelling
                    // op a byte-only edit like `skill_reordered`, and the two are the only
                    // ops whose meaning is unchanged.
                    let reloaded = load_rendered(&render(&mutated, &style));
                    match name {
                        gen::ops::SKILL_REORDERED | gen::ops::TRIGGER_SETTING_RESPELLED => assert!(
                            behaves_the_same(&loaded, &reloaded),
                            "`{name}` loaded to a *different* config:\n{edited}"
                        ),
                        gen::ops::CONST_VALUE => {}
                        _ => assert!(
                            !behaves_the_same(&loaded, &reloaded),
                            "`{name}` loaded to an identical config:\n{edited}"
                        ),
                    }
                }
            }
        }
    }

    /// **Acceptance: a new public semantic field fails to compile.** The exhaustive
    /// destructures in [`super::surface`] are that gate (E0027, plus `deny(unused_variables)`).
    /// This is their runtime half: every `Cover::By` must name an op `arb_mutation` really
    /// draws — so a renamed op cannot leave a stale string behind — and every `Cover::Excused`
    /// must carry a reason for a reviewer to weigh.
    ///
    /// It also closes the table from the other side: `const_value` is the **only** op that
    /// names no model field, because consts are substituted away at load.
    #[test]
    fn every_covered_field_names_a_drawn_op_or_a_reason() {
        let cfg = load_src(
            "sandbox sb { network none }\n\
             agent ag { timeout 1m; worker claude { model \"opus\"; skills sk0 } }\n\
             workflow wf { run_agent ag }\n\
             service sv {\n\
               work_dir \"/w\"\n\
               autostart false\n\
               trigger interval { every 1m }\n\
               sandbox sb\n\
               env { E0 \"v\" }\n\
               run { run_workflow wf }\n\
             }\n",
        );
        assert_eq!(cfg.services[0].env.len(), 1);

        let ops: BTreeSet<&str> = gen::OPS.iter().copied().collect();
        let covers = surface::of(&cfg);
        for cover in &covers {
            match cover {
                Cover::By(names) => {
                    assert!(!names.is_empty(), "a covered field must name an op");
                    for name in *names {
                        assert!(ops.contains(name), "`{name}` is not a drawn mutation op");
                    }
                }
                Cover::Excused(why) => assert!(!why.is_empty(), "an excused field must say why"),
            }
        }

        let claimed: BTreeSet<&str> = covers
            .iter()
            .filter_map(|c| match c {
                Cover::By(names) => Some(*names),
                Cover::Excused(_) => None,
            })
            .flatten()
            .copied()
            .collect();
        let unclaimed: Vec<&str> = ops.difference(&claimed).copied().collect();
        assert_eq!(
            unclaimed,
            [gen::ops::CONST_VALUE],
            "every op but `const_value` must be anchored to a gated model field"
        );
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

    // --- Negative controls ---------------------------------------------------
    //
    // A property that passes because its oracle is vacuous is worse than no property. So
    // each of the three fixes this matrix was written to lock was **reverted, by hand, in the
    // production code**, and the resulting red set recorded. Every revert has since been
    // backed out; what follows is the log, not a switch.
    //
    // They are recorded here rather than wired as `#[ignore]`d tests because an `#[ignore]`d
    // test cannot apply a revert to the crate it links against, and the only alternative — a
    // `cfg` flag that disables a correctness fix — would put a "break me" switch in
    // production code.
    //
    // Reproduce any of them by applying the hunk to `reconcile.rs`, running
    // `cargo test -p afkd-app reconcile_matrix`, then `git checkout crates/app/src/reconcile.rs
    // crates/app/proptest-regressions/` — a failing property writes a regression seed.
    //
    // **Control 1 — the `sandbox`-key fold.** A service confined only by the whole-service
    // `sandbox NAME` property reaches that policy through no `Step::InSandbox`, so
    // `effective_def` folds the name in by hand. Delete the fold:
    //
    // ```diff
    // -    if let Some(name) = &service.sandbox {
    // -        push_unique(&mut refs.sandboxes, name);
    // -    }
    // ```
    //
    // Observed red set: **`one_mutation_drifts_exactly_the_reaching_set` alone** among the
    // properties — beside the two hand rows that name the same route,
    // `a_sandbox_policy_edit_drifts_every_service_it_confines` and
    // `a_const_reaching_only_an_agent_or_a_sandbox_policy_drifts_its_readers`. P1a and P1b
    // stay green.
    //
    // **Control 2 — the span-blindness.** Drop the four `.stripped()` calls that build the
    // `EffectiveDef`, so a moved line becomes a changed service:
    //
    // ```diff
    // -        service: service.clone().stripped(),
    // -        workflows: resolve_sorted(&refs.workflows, …).stripped(),
    // -        agents: resolve_sorted(&refs.agents, …).stripped(),
    // -        sandboxes: resolve_sorted(&refs.sandboxes, …).stripped(),
    // +        service: service.clone(),
    // +        workflows: resolve_sorted(&refs.workflows, …),
    // +        agents: resolve_sorted(&refs.agents, …),
    // +        sandboxes: resolve_sorted(&refs.sandboxes, …),
    // ```
    //
    // Observed red set: **`formatting_only_rewrites_never_drift`,
    // `reordered_definitions_never_drift` *and* `one_mutation_drifts_exactly_the_reaching_set`**,
    // along with every hand-written Axis 1 row and both deterministic style tests
    // (`each_style_axis_lands_in_the_property_it_is_assigned_to`,
    // `a_reordering_style_permutes_the_definition_vectors`) — 14 rows in all.
    //
    // Control 1 does. Control 2 cannot, and the honest reading is that its intent is met and
    // its letter is not: P2 is **inherently** span-sensitive, because it renders its two
    // sides under different styles on purpose — "so a formatting false positive cannot hide
    // inside a true positive" — and even at one style a mutation moves the lines of every
    // definition below it. Making control 2 redden P1 alone would mean rendering P2's two
    // sides identically, which deletes the very thing P2 is for.
    //
    // **Control 3 — the orphan-def comparison.** Restore the presumption an adopted id used
    // to carry, i.e. replace the loop over `adopted` in `reconcile` (`reconcile.rs`) with the two
    // lines it grew out of:
    //
    // ```diff
    // +    stale.extend(adopted.iter().cloned());
    // +    changed.extend(adopted.iter().cloned());
    // ```
    //
    // Observed red set: **`a_readopted_orphan_drifts_exactly_like_a_replaced_service` alone**
    // among the properties, beside the two hand rows that ask the same question of one graph,
    // `an_adopted_id_readded_verbatim_is_neither_changed_nor_stale` and
    // `an_adopted_id_readded_with_only_an_autostart_flip_is_changed_but_never_stale`. P1a,
    // P1b and P2 stay green: `drift_at` asserts the adopted corner is empty, so none of them
    // can reach the code this revert breaks.
    //
    // What the controls do establish is what a control is for: the three red sets are
    // **distinct**, and `{P3}` is disjoint from both `{P2}` and `{P1a, P1b, P2}`. Each fix is
    // load-bearing for a property the other reverts leave green, so none passes on a vacuous
    // oracle.

    proptest! {
        #![proptest_config(proptest_config())]

        /// **P1a — a formatting-only rewrite is not a change.** For any generated config and
        /// any two *preserving* styles, the two renderings load to configs that *behave* the
        /// same and reconcile to an empty `changed` and an empty `stale`. Equality is
        /// `behaves_the_same`, not `semantically_eq`, because the `duration_millis` axis
        /// respells an opaque scalar the schema canonicalizes — and that axis is precisely
        /// where the fast path's other half, an empty wire-metadata diff, says no: the
        /// cadence cell it renders changes, so the reload is applied rather than skipped.
        #[test]
        fn formatting_only_rewrites_never_drift(cfg in arb_config(), s1 in arb_preserving_style(), s2 in arb_preserving_style()) {
            let old = load_rendered(&render(&cfg, &s1));
            let new = load_rendered(&render(&cfg, &s2));
            prop_assert!(behaves_the_same(&old, &new), "two styles of one config must mean the same thing");
            prop_assert!(drift_between(&old, &new).is_empty(), "a restyled config drifted a service");
        }

        /// **P1b — reordering definitions is not a change to any service.** The half of the
        /// old P1 it could not absorb: rotating each definition group left by one permutes
        /// `Config::{sandboxes,agents,workflows,services}`, so the two sides are **not**
        /// semantically equal, and P1a's first assertion would fail on a rewrite that is
        /// nonetheless a pure no-op for every service.
        ///
        /// So this asserts the weaker, true thing — nothing drifts — plus the reason the
        /// weakening is necessary rather than convenient: the two configs really do differ.
        /// An effective def resolves each dependency **by name**; position is not meaning.
        #[test]
        fn reordered_definitions_never_drift(cfg in arb_config(), s1 in arb_preserving_style(), s2 in arb_reordering_style()) {
            prop_assert_ne!(render_src(&cfg, &s1), render_src(&cfg, &s2), "the two renderings must differ");
            let old = load_rendered(&render(&cfg, &s1));
            let new = load_rendered(&render(&cfg, &s2));
            prop_assert!(!behaves_the_same(&old, &new), "a rotation must permute a definition vector, or this belongs in P1a");
            prop_assert!(drift_between(&old, &new).is_empty(), "a reordered definition drifted a service");
        }

        /// **P2 — one semantic mutation drifts exactly the reaching set.** The two sides
        /// are rendered under *different* styles — the full alphabet, `rotate` included, so
        /// every style axis is crossed with every mutation — and a formatting false positive
        /// therefore cannot hide inside a true positive: `changed` must equal the oracle's
        /// reaching set, no more and no less. The `SandboxPolicy` arm covers both the
        /// `in_sandbox` and the service-level `sandbox` route to a policy.
        ///
        /// Both oracles are asserted, because they are two questions: `expect` is the set
        /// whose *definition* differs, `expect_stale` the set whose *running instance* would
        /// behave differently — which the `autostart` op alone separates.
        #[test]
        fn one_mutation_drifts_exactly_the_reaching_set(
            cfg in arb_config(),
            s1 in arb_style(),
            s2 in arb_style(),
            mut mutation in arb_mutation(),
        ) {
            mutation.normalize(&cfg);
            let mutated = mutation.apply(&cfg);
            let old = load_rendered(&render(&cfg, &s1));
            let new = load_rendered(&render(&mutated, &s2));

            let mut expected = mutation.expect(&cfg);
            expected.sort();
            let mut expected_stale = mutation.expect_stale(&cfg);
            expected_stale.sort();
            // `drift_sets` runs at both run states: it also asserts `changed` is run-state-
            // agnostic, `stale ⊆ changed`, and that nothing is stale with nothing running.
            // Every expected service is in `old`, so its all-running set makes `∩ running`
            // the identity here.
            let (changed, stale) = drift_sets(&old, &new);
            prop_assert_eq!(changed, expected, "mutation: {:?}", mutation);
            prop_assert_eq!(stale, expected_stale, "mutation: {:?}", mutation);
        }

        /// **P3 — a re-adopted orphan drifts exactly like a replaced service.** The corner
        /// [`drift_sets`] refuses to enter: a service is cut out of the config while it keeps
        /// running (reload 1, which stashes its effective def), then pasted back (reload 2).
        ///
        /// Pasted back **verbatim** — under a different style, so the comparison is the
        /// span-blind one — it drifts nothing. Pasted back with **any** of the 20 mutation
        /// ops applied to the graph, it drifts by the *same oracle a replaced service obeys*:
        /// `expect`/`expect_stale`, computed from the generated graph and never from
        /// `effective_def`. So the adopt path inherits `autostart`'s carve-out, the sandbox
        /// and workflow closures, and every op a future change adds to the alphabet.
        ///
        /// That is why no dedicated `Mutation` op is added for adopt: an op is a single edit
        /// to one graph (`apply(&GenConfig) -> GenConfig`), while orphan-then-re-add is a
        /// two-reload *sequence*. Drawing the whole alphabet through this property covers the
        /// adopt path with every op at once, under the same compile-time `surface` contract.
        ///
        /// The service is removed from the **loaded `Config`**, not from the `GenConfig`:
        /// `GenConfig` names services by vector index, so dropping one would rename its
        /// successors and invalidate the oracle. Dropping a `Service` leaves every shared
        /// definition, and every other service's closure, intact.
        #[test]
        fn a_readopted_orphan_drifts_exactly_like_a_replaced_service(
            cfg in arb_config(),
            s1 in arb_style(),
            s2 in arb_style(),
            mut mutation in arb_mutation(),
            target in IDX,
        ) {
            mutation.normalize(&cfg);
            let target = format!("sv{}", target % cfg.services.len());
            let full = load_rendered(&render(&cfg, &s1));
            let running: HashSet<String> = full.services.iter().map(|s| s.name.clone()).collect();
            let mut without = full.clone();
            without.services.retain(|s| s.name != target);

            // Reload 1: the target leaves the config while it is still running.
            let cor = ConfigOfRecord { config: full, ..Default::default() };
            let orphaning = reconcile(&cor, &without, &running);
            prop_assert_eq!(&orphaning.orphaned, &vec![target.clone()]);
            prop_assert!(orphaning.orphan_defs.contains_key(&target), "the orphan's def is stashed");
            let cor = ConfigOfRecord {
                config: without,
                orphan_defs: Arc::new(OrphanStash::new(orphaning.orphan_defs)),
            };

            // Reload 2a: the target comes back verbatim, restyled. Nothing drifted — neither
            // the adopted id (against its stash) nor any of its neighbours (against the cor).
            let verbatim = load_rendered(&render(&cfg, &s2));
            let readopted = reconcile(&cor, &verbatim, &running);
            prop_assert_eq!(&readopted.adopted, &vec![target.clone()]);
            prop_assert!(readopted.changed.is_empty(), "a verbatim re-add changed {:?}", readopted.changed);
            prop_assert!(readopted.stale.is_empty(), "a verbatim re-add staled {:?}", readopted.stale);
            prop_assert!(readopted.orphan_defs.is_empty(), "the adopted id's stash entry is dropped");

            // Reload 2b: the target comes back with one semantic edit somewhere in the graph.
            // Whether the edit lands on the adopted service, on a neighbour, or on a shared
            // definition the adopted service reaches transitively, the two oracles hold.
            let edited = load_rendered(&render(&mutation.apply(&cfg), &s2));
            let drifted = reconcile(&cor, &edited, &running);
            prop_assert_eq!(&drifted.adopted, &vec![target.clone()]);
            prop_assert!(drifted.orphan_defs.is_empty(), "the adopted id's stash entry is dropped");

            let sorted = |mut v: Vec<String>| { v.sort(); v };
            let mut expected = mutation.expect(&cfg);
            expected.sort();
            let mut expected_stale = mutation.expect_stale(&cfg);
            expected_stale.sort();
            prop_assert_eq!(sorted(drifted.changed), expected, "mutation: {:?}", mutation);
            prop_assert_eq!(sorted(drifted.stale), expected_stale, "mutation: {:?}", mutation);
        }
    }
}
