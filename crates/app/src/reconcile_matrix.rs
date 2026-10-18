//! The reload-staleness spec: **drift means semantic drift** (ADR-0028 amendment).
//!
//! `ctrl+r` marks a running service *stale* when its [`EffectiveDef`](super::EffectiveDef)
//! drifted, and the only cure for a stale service is a restart: `on_stop`, a fresh
//! `on_start`, a killed in-flight run, a re-armed trigger. So the marker must run
//! **exactly** when that cost is justified. Both failure directions are bugs, and each is
//! worse than a missing feature:
//!
//! - a **false positive** (a comment marks the file's every service) destroys the
//!   signal — the only safe response becomes "restart everything", which is precisely
//!   the disruption the marker exists to avoid;
//! - a **false negative** (an edited sandbox policy marks nothing) silently changes a
//!   service's confinement at the next restart.
//!
//! This module holds the matrix's dependency axes over v2 code: a semantic edit to a
//! dependency a service's code *reaches* drifts it (Axis 3), an edit to one it does not
//! reach does not (Axis 4), and a comment or layout edit drifts nothing. Every row goes
//! through [`drift_between`], which asserts the run-state product `stale == changed ∩
//! running` on the way. The orphan/adopt corners are `reconcile`'s own tests.
//!
//! Axis 7 (the end-to-end reload lock) lives with the reload wiring in the headless run
//! loop (`headless_reload`), exercised end-to-end by the `cli` crate's `e2e_headless`
//! suite (a wire/SIGHUP reload applied on the run path).

use std::collections::HashSet;
use std::sync::Arc;

use afkd_config::{Config, Step};
use afkd_lang::ir;

use super::{effective_def, ConfigOfRecord, Reconcile};
use crate::factories::BuiltinSchema;
use crate::testconfig::reload_src;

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

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

// --- Axes 3 + 4 on v2: code reaches agents, sandboxes and procs -------------

/// The Axis 3/4 fixture, where a service reaches its agents,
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
