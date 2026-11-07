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

use afkd_lang::ir;
use afkd_lang::Config;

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

/// Reconciles `old` → `new` at **one** run state and returns `(changed, stale)`, both sorted.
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

/// Reconciles `old` → `new` at **both** run states and returns `(changed, stale)` — the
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
    v.iter().map(|s| (*s).to_owned()).collect()
}

// --- Axes 3 + 4 on v2: code reaches agents, sandboxes and procs -------------

/// The Axis 3/4 fixture, where a service reaches its agents,
/// sandboxes and procs only through its code. `reacher` reaches `aa` and `sa` through
/// the proc `wa`, `al` through a local and `ap` as an argument to `ask`; `bystander`
/// reaches `sb` by its `sandbox` key, `ab` by a send and `wb` by a call; nothing reaches
/// `au`.
const A3_V2: &str = r#"import "afkd"; import "service:manual"; import "agent:claude"

sa :: sandbox { network off }
sb :: sandbox { network host }

aa :: claude.agent(~timeout=1h, ~model="opus")
ab :: claude.agent(~model="sonnet")
al :: claude.agent(~model="sonnet")
ap :: claude.agent(~model="sonnet")
au :: claude.agent(~model="sonnet")

wa :: proc() {
  with sandbox(sa) {
    _ = aa("review the diff — 日本語のコメントも")
  }
}

wb :: proc() {
  $ echo b
}

ask :: proc(a: claude.Agent) {
  _ = a("plan the next step")
}

reacher :: service(manual) {
  on_run proc(run: afkd.Run) {
    wa()
    l := al
    _ = l("summarise\nthe thread")
    ask(ap)
  }
}

bystander :: service(manual) {
  sandbox sb
  on_run proc(run: afkd.Run) {
    wb()
    _ = ab("triage")
  }
}
"#;

/// [`drift_between`] over the v2 programs `old` and `new`, loaded from one dir as a
/// reload reads them.
fn drift_v2(old: &str, new: &str) -> Vec<String> {
    let (old, new) = reload_src(old, new);
    drift_between(&old, &new)
}

/// Asserts `edit` drifts exactly `expected`, from the v2 program `src`.
fn drifts(src: &str, edit: &str, replacement: &str, expected: &[&str]) {
    assert!(src.contains(edit), "fixture no longer contains `{edit}`");
    assert_eq!(
        drift_v2(src, &src.replace(edit, replacement)),
        names(expected),
        "editing `{edit}` must drift exactly {expected:?}"
    );
}

/// A proc held in a constant, called through a loop variable — a reach edge of its own.
const PROC_VALUE: &str = r#"import "afkd"; import "service:manual"; import "agent:claude"

g :: claude.agent(~model="opus")
o :: claude.agent(~model="opus")

groom :: proc() {
  _ = g("groom")
}

HOOKS :: [ groom ]

nightly :: service(manual) {
  on_run proc(run: afkd.Run) {
    for hook in HOOKS {
      hook()
    }
  }
}

other :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = o("x")
  }
}
"#;

/// A schema instance's slot, called through the instance.
const INSTANCE_SLOT: &str = r#"import "afkd"; import "service:manual"; import "agent:claude"

s :: claude.agent(~model="opus")
o :: claude.agent(~model="opus")

Target :: schema {
  host:    str,
  on_done: proc(),
}

staging :: Target {
  host "staging.example.com"
  on_done proc() {
    _ = s("groom the deploy of #{staging.host} — 日本")
  }
}

deployer :: service(manual) {
  on_run proc(run: afkd.Run) {
    staging.on_done()
  }
}

other :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = o("x")
  }
}
"#;

#[test]
fn a_v2_edit_drifts_exactly_the_services_whose_code_reaches_it() {
    // One row per reach edge. In [`A3_V2`]: an agent reached only through a called proc
    // (the live miss: `aa`'s timeout doubled), one sent to by a service's own slot, one
    // held in a local and one passed as an argument; a sandbox entered by a `with` inside a
    // called proc and one named by the `sandbox` key; a proc a service calls, directly or
    // as `ask`. Then a proc value called through a loop variable, and a schema instance's
    // slot called through the instance. An agent nothing reaches drifts nothing.
    let model = |agent: &str, from: &str, to: &str| {
        (
            format!("{agent} :: claude.agent(~model=\"{from}\")"),
            format!("{agent} :: claude.agent(~model=\"{to}\")"),
        )
    };
    let rows: Vec<(&str, (String, String), &[&str])> = vec![
        (
            A3_V2,
            (
                "aa :: claude.agent(~timeout=1h, ~model=\"opus\")".into(),
                "aa :: claude.agent(~timeout=2h, ~model=\"opus\")".into(),
            ),
            &["reacher"],
        ),
        (A3_V2, model("ab", "sonnet", "haiku"), &["bystander"]),
        (A3_V2, model("al", "sonnet", "haiku"), &["reacher"]),
        (A3_V2, model("ap", "sonnet", "haiku"), &["reacher"]),
        (A3_V2, model("au", "sonnet", "haiku"), &[]),
        (
            A3_V2,
            (
                "sa :: sandbox { network off }".into(),
                "sa :: sandbox { network loopback }".into(),
            ),
            &["reacher"],
        ),
        (
            A3_V2,
            (
                "sb :: sandbox { network host }".into(),
                "sb :: sandbox { network off }".into(),
            ),
            &["bystander"],
        ),
        (
            A3_V2,
            (
                "    _ = aa(\"review the diff — 日本語のコメントも\")\n".into(),
                "    _ = aa(\"review the diff — 日本語のコメントも\")\n    $ echo more\n".into(),
            ),
            &["reacher"],
        ),
        (
            A3_V2,
            ("  $ echo b\n".into(), "  $ echo changed\n".into()),
            &["bystander"],
        ),
        (
            A3_V2,
            (
                "  _ = a(\"plan the next step\")\n".into(),
                "  _ = a(\"plan the next two steps\")\n".into(),
            ),
            &["reacher"],
        ),
        (PROC_VALUE, model("g", "opus", "haiku"), &["nightly"]),
        (INSTANCE_SLOT, model("s", "opus", "haiku"), &["deployer"]),
    ];
    for (src, (edit, replacement), expected) in rows {
        drifts(src, &edit, &replacement, expected);
    }
}

/// Slots written as a proc's name: two services' `on_run`, another's, and a schema
/// instance's slot called through the instance.
const NAMED_SLOT: &str = r#"import "afkd"; import "service:manual"; import "agent:claude"

g :: claude.agent(~model="opus")

/// Builds the release and asks for a review.
build :: proc(run: afkd.Run) {
  $ cargo build --release
  _ = g("review the build — 日本語 ✓")
}

other :: proc(run: afkd.Run) {
  $ echo other
}

note :: proc() {
  $ echo "deployed — 配備"
}

Target :: schema {
  host:    str,
  on_done: proc(),
}

staging :: Target {
  host    "staging.example.com"
  on_done note
}

ship :: service(manual) {
  work_dir "/srv/app"
  on_run   build
}

ship_staging :: service(manual) {
  work_dir "/srv/app-staging"
  on_run   build
}

bystander :: service(manual) {
  on_run other
}

deployer :: service(manual) {
  on_run proc(run: afkd.Run) {
    staging.on_done()
  }
}
"#;

#[test]
fn a_v2_edit_to_a_proc_a_slot_names_drifts_every_service_naming_it() {
    // A slot written as a proc's name holds that proc's code, so an edit to its body, or
    // to an agent it reaches, drifts every service that names it and no other; a comment
    // inside it drifts nothing. An instance's slot written as a proc's name is reached
    // through the instance.
    let rows: [(&str, &str, &[&str]); 5] = [
        (
            "  $ cargo build --release\n",
            "  $ cargo build --release --locked\n",
            &["ship", "ship_staging"],
        ),
        (
            "  $ cargo build --release\n",
            "  // build it first — まず\n  $ cargo build --release\n",
            &[],
        ),
        (
            "g :: claude.agent(~model=\"opus\")",
            "g :: claude.agent(~model=\"haiku\")",
            &["ship", "ship_staging"],
        ),
        ("  $ echo other\n", "  $ echo changed\n", &["bystander"]),
        (
            "  $ echo \"deployed — 配備\"\n",
            "  $ echo \"deployed ✓\"\n",
            &["deployer"],
        ),
    ];
    for (edit, replacement, expected) in rows {
        drifts(NAMED_SLOT, edit, replacement, expected);
    }
}

#[test]
fn a_v2_proc_cycle_terminates_and_still_drifts() {
    // The checker refuses every recursive call, through a proc value too, so no loaded
    // program holds a cycle: splice `q → p` and `q → q` into the IR by hand, as a guard
    // against the walk ever recursing forever.
    let src = r#"import "afkd"; import "service:manual"; import "agent:claude"

c :: claude.agent(~model="opus")

p :: proc() {
  _ = c("x")
  q()
}

q :: proc() {
  $ echo q
}

reacher :: service(manual) {
  on_run proc(run: afkd.Run) {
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
        for callee in ["p", "q"] {
            Arc::make_mut(&mut q.code).body.stmts.push(ir::Stmt {
                kind: ir::StmtKind::Expr(ir::Expr::Call {
                    callee: ir::Callee::Proc(callee.to_owned()),
                    args: Vec::new(),
                }),
                line: 0,
            });
        }
    };
    let edited = src.replace("model=\"opus\"", "model=\"haiku\"");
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
fn a_comment_or_layout_edit_to_a_reached_v2_definition_drifts_nothing() {
    let edited = A3_V2
        .replace(
            "  with sandbox(sa) {\n",
            "  // confine the review to the repo\n\n  with sandbox(sa) {\n",
        )
        .replace(
            "aa :: claude.agent(~timeout=1h, ~model=\"opus\")",
            "// the reviewer, at most an hour a turn\naa :: claude.agent(\n  ~timeout=1h,\n\n  ~model=\"opus\",\n)\n",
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
    drifts(
        A3_V2,
        "aa :: claude.agent(~timeout=1h, ~model=\"opus\")",
        "aa :: claude.agent(~timeout=2h, ~model=\"opus\")",
        &["reacher"],
    );
}
