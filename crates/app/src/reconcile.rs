//! The reload reconcile model: what a reloaded config means for the services already
//! running. [`reconcile`] sorts the service ids into `added`, `replaced`, `orphaned`,
//! `dropped` and `adopted`, and answers which `changed` and which running ones went `stale`.
//! [`effective_def`] is what those compare: the service block, every shared definition it
//! reaches, and the global `runs_dir`, span-stripped, so drift means semantic drift and a
//! reflowed comment costs no restart. The `reconcile_matrix` child is the specification.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use afkd_engine::sync::lock;
use afkd_lang::{
    Agent, Config, RunsDirSetting, Sandbox, Service, SettingsSchema, StripSpans, Workflow,
};
use afkd_plugin_host::reach::{collect_reachable_refs, push_unique, ReachableRefs, Within};

// The reload-staleness spec, the Axis 1–6 matrix over `reconcile` and `effective_def`, in a
// file of its own since it is long.
#[cfg(test)]
mod reconcile_matrix;

/// The config-of-record: the last-good [`Config`], each configuration's part of it and the
/// shared orphan stash, swapped on a successful reload.
#[derive(Default)]
pub(crate) struct ConfigOfRecord {
    /// The last-good config, the reconcile baseline.
    pub config: Config,
    /// Each configuration a joined daemon runs, its last good config under its name, which a
    /// save that does not run falls back to; empty on a daemon running its own files.
    pub configurations: BTreeMap<String, Config>,
    /// Each configuration's last good config with every service it declares, before the machine
    /// placed it, under its name: what a later frame places anew, as `configurations` holds it
    /// placed. Keyed as `configurations` is.
    pub wholes: BTreeMap<String, Config>,
    /// The orphan stash, shared with the host's reporter so the reload path and an orphan's
    /// stop edge mutate one map. Only ever installed into, never swapped.
    pub orphan_defs: Arc<OrphanStash>,
}

/// The [`EffectiveDef`] of every orphaned service still running, the baseline a re-adopt
/// compares against, so one pasted back verbatim reports the drift it really has. A name is
/// here iff it is absent from the config and still running; it also leaves the moment its
/// instance stops ([`release`](Self::release)). Shared across threads, its locks
/// poison-tolerant so one panicking holder cannot wedge the reload path.
///
/// A removed service is dropped exactly once, by whichever of its stop edge and the reload
/// comes second. The stash is where they meet, in three orders:
/// - the stop edge completes before the reload reads the running set: the name is not
///   running, so `reconcile` puts it in `dropped`;
/// - the reload orphans it first: the entry is stashed and the later stop edge's
///   [`release`](Self::release) finds it and drops the service;
/// - the stop edge lands inside the reload, between its running read and its
///   [`install`](Self::install): `release` finds no entry and leaves a *mark*, and `install`
///   hands the marked name back instead of stashing it, so the reload drops it.
///
/// A stop edge caught between leaving the running set and its `release` while the reload
/// reads the running set is the one window a mark cannot cover (an unmarked name that is not
/// running may equally be a parked service that never ran). A stop edge therefore holds the
/// [`stop_edge`](Self::stop_edge) guard whole, and the reload reads the running set through
/// [`read_running`](Self::read_running), which takes the same lock: it sees each edge either
/// complete or not yet begun.
#[derive(Default)]
pub(crate) struct OrphanStash {
    state: std::sync::Mutex<StashState>,
    /// Held by a stop edge whole and by the reload around its running read.
    edge: std::sync::Mutex<()>,
}

/// What an [`OrphanStash`] guards: the entries, and the marks left since the running read.
#[derive(Default)]
struct StashState {
    defs: HashMap<String, EffectiveDef>,
    /// Names whose stop edge found no entry since the last running read and has not been
    /// re-armed: stopped, and not for `install` to stash.
    marks: HashSet<String>,
}

impl OrphanStash {
    /// A stash pre-filled with `defs`, for the tests.
    #[cfg(test)]
    pub(crate) fn new(defs: HashMap<String, EffectiveDef>) -> Self {
        Self {
            state: std::sync::Mutex::new(StashState {
                defs,
                marks: HashSet::new(),
            }),
            edge: std::sync::Mutex::new(()),
        }
    }

    /// A clone of the stash, so a reader does not hold the lock across its work.
    pub(crate) fn snapshot(&self) -> HashMap<String, EffectiveDef> {
        lock(&self.state).defs.clone()
    }

    /// The guard a stop edge holds whole, so the reload's [`read_running`](Self::read_running)
    /// sees the edge complete or not yet begun. The edge takes it first and never re-enters a
    /// reporter or the reload while holding it.
    pub(crate) fn stop_edge(&self) -> std::sync::MutexGuard<'_, ()> {
        lock(&self.edge)
    }

    /// Runs `read`, the reload's read of the running set, with no stop edge half done, and
    /// clears the marks first: a mark means *stopped since the running read*, so each read
    /// starts afresh. `read` must take no lock a stop edge holds across its own work.
    pub(crate) fn read_running<T>(&self, read: impl FnOnce() -> T) -> T {
        let _edge = lock(&self.edge);
        lock(&self.state).marks.clear();
        read()
    }

    /// Installs a freshly reconciled stash, and returns the names it kept out: each name of
    /// `next` that was marked, because its stop edge found no entry after the running read
    /// and so has already come and gone. The reload drops those itself; a stop edge whose
    /// [`release`](Self::release) runs after this finds the entry and drops the service, so
    /// exactly one side drops each name. Clears the marks. A survivor that was released
    /// during the reconcile is overwritten back in, so one entry can outlive its stop edge;
    /// harmless, since its card is already gone and the next reload prunes it.
    pub(crate) fn install(&self, mut next: HashMap<String, EffectiveDef>) -> Vec<String> {
        let mut state = lock(&self.state);
        let mut settled: Vec<String> = next
            .keys()
            .filter(|name| state.marks.contains(*name))
            .cloned()
            .collect();
        settled.sort();
        for name in &settled {
            next.remove(name);
        }
        state.marks.clear();
        state.defs = next;
        settled
    }

    /// Releases `name`'s entry, reporting whether it was a live orphan: the host drops the
    /// card iff this is `true`. On a miss it leaves a mark, so a reload that read the running
    /// set before this edge, and has not yet installed, does not stash the name as an orphan
    /// nobody will ever drop. The stop edge calls this last, after its status entry is
    /// written and its card appended, so a marked name is already fully stopped.
    pub(crate) fn release(&self, name: &str) -> bool {
        let mut state = lock(&self.state);
        let held = state.defs.remove(name).is_some();
        if !held {
            state.marks.insert(name.to_owned());
        }
        held
    }

    /// Clears `name`'s mark: it was re-armed, so it is no longer stopped since the running
    /// read.
    pub(crate) fn unmark(&self, name: &str) {
        lock(&self.state).marks.remove(name);
    }
}

/// A service's effective definition: its block, the agents, sandboxes and procs it reaches,
/// and the global `runs_dir` its runs are written under, so an edit to any of them is drift.
/// Stored span-stripped, so `PartialEq` is semantic identity and a comment added above a
/// service costs no restart. Also stashed for an orphan, so a re-adopt is a comparison, not a
/// presumption. A provider-declared setting compares by value, `every "60s"` equal to
/// `every "1m"`; an undeclared one keeps its spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveDef {
    service: Service,
    /// The reachable procs, sorted by name, so a shared proc's edit drifts every caller.
    workflows: Vec<Workflow>,
    /// The referenced agents, sorted by name.
    agents: Vec<Agent>,
    /// The referenced sandboxes, sorted by name.
    sandboxes: Vec<Sandbox>,
    /// The global run base, which no service block reaches but which decides where every
    /// next run is written: its edit drifts every service, running ones `stale` too.
    runs_dir: Option<RunsDirSetting>,
}

impl EffectiveDef {
    /// This definition with `autostart` erased, a running instance's view of its config:
    /// `autostart` is read only at boot. A clone-and-erase projection, so `stale ⊆ changed`
    /// holds by construction and a new field is compared by default.
    fn autostart_blind(&self) -> Self {
        let mut blind = self.clone();
        blind.service.autostart = false;
        blind
    }
}

/// Computes a service's [`EffectiveDef`] against `config`: walks its code and the procs it
/// reaches, once each, and snapshots what they reference, plus the global `runs_dir`. Pure.
pub(crate) fn effective_def(config: &Config, service: &Service) -> EffectiveDef {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows = Vec::new();
    let within = Within::service(config, service);
    // The whole-service `jail NAME` wraps every slot later, so the code never names it,
    // but an edit to that policy still changes the service and must drift.
    // The built-in jail `unconfined` is no definition, so there is no policy to drift (§8.3).
    if let Some(name) = service
        .sandbox
        .as_ref()
        .filter(|name| *name != afkd_lang::UNCONFINED)
    {
        push_unique(&mut refs.sandboxes, &within.named(name));
    }
    for body in service.bodies() {
        collect_reachable_refs(body, within, &mut refs, &mut seen_workflows);
    }
    EffectiveDef {
        service: service.clone().stripped(),
        workflows: resolve_sorted(&refs.workflows, &config.workflows, |w| &w.name).stripped(),
        agents: resolve_sorted(&refs.agents, &config.agents, |a| &a.name).stripped(),
        sandboxes: resolve_sorted(&refs.sandboxes, &config.sandboxes, |s| &s.name).stripped(),
        // Stripped like the rest, for the callers that pass a non-canonical config.
        runs_dir: config.runs_dir.clone().stripped(),
    }
}

/// Resolves `names` in `defs`, dropping the gone ones, sorted so comparison is structural.
fn resolve_sorted<T: Clone>(names: &[String], defs: &[T], name_of: impl Fn(&T) -> &str) -> Vec<T> {
    let mut out: Vec<T> = names
        .iter()
        .filter_map(|n| defs.iter().find(|d| name_of(d) == n.as_str()).cloned())
        .collect();
    out.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    out
}

/// The result of reconciling a reloaded config against the running set:
/// - `added`: a new id, inserted as Stopped;
/// - `replaced`: an id in both, its recipe replaced;
/// - `orphaned`: a removed id still running, kept and flagged;
/// - `dropped`: a removed id not running (or stopped by the stash install), its card dropped;
/// - `adopted`: a returning id whose orphan still runs, re-bound, compared against the stash;
/// - `stale`: the running ids of `replaced ∪ adopted` whose instance would behave
///   differently, by the autostart-blind def: the 🕸️ marker;
/// - `changed`: the ids of `replaced ∪ adopted` whose definition differs at all, whatever
///   their run state: the reload summary's count;
/// - `orphan_defs`: the stash for the next config-of-record.
pub(crate) struct Reconcile {
    pub added: Vec<String>,
    /// Ids present in both configs. The reload needs no per-id action for them, since the
    /// config-of-record is swapped whole.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "read only by this module's tests and its `reconcile_matrix` child"
        )
    )]
    pub replaced: Vec<String>,
    pub orphaned: Vec<String>,
    /// A removed id that is not running at the reload's read of the running set, or whose stop
    /// edge settled before the stash install; its card dropped on apply.
    pub dropped: Vec<String>,
    /// A returning orphan re-adopted this reload, broadcast so its card comes back.
    pub adopted: Vec<String>,
    pub stale: Vec<String>,
    /// Every id whose definition drifted, running or not. The def is stripped, so a purely
    /// cosmetic edit is invisible here; the reload's wire-metadata diff carries it, and the
    /// summary's count is the union of the two.
    pub changed: Vec<String>,
    /// The stash for the next config-of-record: the surviving entries plus the newly
    /// orphaned ids, snapshotted against the old config, the only one defining them.
    /// Returned, so `reconcile` stays pure.
    pub orphan_defs: HashMap<String, EffectiveDef>,
}

/// What a config means: span-stripped, every provider-declared duration canonicalized. The
/// one definition both comparisons below read, so they cannot answer differently. Only ever
/// compared, never rendered or handed to a provider.
fn canonical(config: &Config, schema: &dyn SettingsSchema) -> Config {
    let mut out = config.clone().stripped();
    afkd_lang::canonicalize_durations(&mut out, schema);
    out
}

/// Whether `a` behaves the same as `b`: the reload's "Config unchanged" fast path, which a
/// formatting-only rewrite must hit.
pub(crate) fn behaves_the_same(a: &Config, b: &Config, schema: &dyn SettingsSchema) -> bool {
    canonical(a, schema) == canonical(b, schema)
}

/// Reconciles a reloaded `new` config against the config-of-record `old` and the `running`
/// set: the cases by membership, `stale` by autostart-blind drift on the running subset,
/// every comparison over the [`canonical`] forms. `schema` is static data, which keeps this
/// pure.
pub(crate) fn reconcile(
    old: &ConfigOfRecord,
    new: &Config,
    running: &HashSet<String>,
    schema: &dyn SettingsSchema,
) -> Reconcile {
    // Both sides reduced to what they mean, so the stash is canonical too.
    let old_config = canonical(&old.config, schema);
    let new = &canonical(new, schema);
    // Read once, so a concurrent `release` cannot change the verdicts mid-computation.
    let stashed = old.orphan_defs.snapshot();

    let old_names: HashSet<&str> = old_config
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let new_names: HashSet<&str> = new.services.iter().map(|s| s.name.as_str()).collect();

    let mut added = Vec::new();
    let mut replaced = Vec::new();
    let mut adopted = Vec::new();
    for svc in &new.services {
        let name = &svc.name;
        if old_names.contains(name.as_str()) {
            replaced.push(name.clone());
        } else if running.contains(name) {
            adopted.push(name.clone());
        } else {
            added.push(name.clone());
        }
    }

    // A removed id splits on whether it is still running.
    let mut orphaned = Vec::new();
    let mut dropped = Vec::new();
    for svc in &old_config.services {
        let name = &svc.name;
        if !new_names.contains(name.as_str()) {
            if running.contains(name) {
                orphaned.push(name.clone());
            } else {
                dropped.push(name.clone());
            }
        }
    }

    // `changed` is every replaced id whose def differs; `stale` the running ones whose
    // autostart-blind projection differs.
    let mut changed = Vec::new();
    let mut stale = Vec::new();
    for name in &replaced {
        let old_svc = old_config.services.iter().find(|s| &s.name == name);
        let new_svc = new.services.iter().find(|s| &s.name == name);
        if let (Some(o), Some(n)) = (old_svc, new_svc) {
            let (old_def, new_def) = (effective_def(&old_config, o), effective_def(new, n));
            if old_def != new_def {
                changed.push(name.clone());
                if running.contains(name) && old_def.autostart_blind() != new_def.autostart_blind()
                {
                    stale.push(name.clone());
                }
            }
        }
    }
    // An adopted id compares against its stashed def, read before the prune below, so an
    // orphan pasted back verbatim drifted nothing. A missing entry is unreachable through the
    // reload wiring; fail safe by presuming drift.
    for name in &adopted {
        let Some(n) = new.services.iter().find(|s| &s.name == name) else {
            continue;
        };
        let new_def = effective_def(new, n);
        match stashed.get(name) {
            Some(old_def) if *old_def == new_def => {} // Re-added verbatim: neither.
            Some(old_def) => {
                changed.push(name.clone());
                if old_def.autostart_blind() != new_def.autostart_blind() {
                    stale.push(name.clone());
                }
            }
            None => {
                changed.push(name.clone());
                stale.push(name.clone());
            }
        }
    }

    // The filter is the whole pruning story: a returned id leaves, a dead orphan leaves (a
    // crash emits no stop edge), a persistent orphan stays. New orphans are snapshotted
    // against the old config.
    let mut orphan_defs: HashMap<String, EffectiveDef> = stashed
        .iter()
        .filter(|(name, _)| !new_names.contains(name.as_str()) && running.contains(*name))
        .map(|(name, def)| (name.clone(), def.clone()))
        .collect();
    for name in &orphaned {
        if let Some(svc) = old_config.services.iter().find(|s| &s.name == name) {
            orphan_defs.insert(name.clone(), effective_def(&old_config, svc));
        }
    }

    Reconcile {
        added,
        replaced,
        orphaned,
        dropped,
        adopted,
        stale,
        changed,
        orphan_defs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testconfig::load_src;

    /// A `service(interval)` named `name` whose `on_run` runs `cmd`, with `every 1s` and
    /// `settings` (each line ending in a newline).
    fn service(name: &str, settings: &str, cmd: &str) -> String {
        format!("{name} :: service(interval) {{\n  every 1s\n{settings}  on_run proc(run: afkd.Run) {{\n    $ {cmd}\n  }}\n}}\n")
    }

    /// The one-file program holding `services`, with the std imports they use.
    fn program(services: &[String]) -> String {
        let imports = crate::testconfig::kind_imports("interval");
        format!("{imports}\n\n{}", services.join("\n"))
    }

    /// The one-file program of plain services, each a `(name, command)`.
    fn services(defs: &[(&str, &str)]) -> String {
        let defs: Vec<String> = defs
            .iter()
            .map(|(name, cmd)| service(name, "", cmd))
            .collect();
        program(&defs)
    }

    /// §7.5: an agent named only as a compiled-in kind's `session` agent is reached, so
    /// the drift snapshot still closes over its definition, but is no use its `session`
    /// setting governs. A plain send is one, and so is the agent
    /// passed to a proc, beside the session or inside its argument.
    #[test]
    fn an_agent_only_opened_a_session_with_is_reached_but_not_used() {
        let config = load_src(&format!(
            "{}; import \"ai:claude\"\n\n\
             opened :: agent(claude) {{ model \"haiku\" }}\n\
             sent :: agent(claude) {{ model \"haiku\" }}\n\
             passed :: agent(claude) {{ model \"haiku\" }}\n\
             picked :: agent(claude) {{ model \"haiku\" }}\n\n\
             relay :: proc(a: claude.Agent) {{\n  _ = ask a(\"relay «this» — 日本\")\n}}\n\n\
             pick :: proc(a: claude.Agent) -> claude.Agent {{\n  return a\n}}\n\n\
             nightly :: service(interval) {{\n  every 1h\n  jail unconfined\n  \
             on_run proc(run: afkd.Run) {{\n    \
             o := claude.session(opened)\n    _ = ask o(\"hi\")\n    \
             k := claude.session(opened, key=\"board ✓\")\n    _ = ask k(\"hi\")\n    \
             s := claude.session(sent)\n    _ = ask s(\"in the session\")\n    \
             _ = ask sent(\"then plainly\")\n    \
             relay(passed)\n    \
             p := claude.session(pick(picked))\n    _ = ask p(\"picked\")\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let mut refs = ReachableRefs::default();
        let mut seen_workflows = Vec::new();
        for body in service.bodies() {
            let within = Within::service(&config, service);
            collect_reachable_refs(body, within, &mut refs, &mut seen_workflows);
        }
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        assert_eq!(sorted(refs.agents), ["opened", "passed", "picked", "sent"]);
        assert_eq!(sorted(refs.used_agents), ["passed", "picked", "sent"]);
        let def = effective_def(&config, service);
        let agents: Vec<&str> = def.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(agents, ["opened", "passed", "picked", "sent"]);
    }

    /// §9.1: a local made by a call is reached and used as a declared agent is, under
    /// its identity, whether its code makes it with a value it picked or with values
    /// known at load, and the drift snapshot closes over its agent.
    #[test]
    fn a_local_agent_is_reached_and_used_under_its_identity() {
        let config = load_src(&format!(
            "{}; import \"ai:claude\"\n\n\
             nightly :: service(interval) {{\n  every 1h\n  jail unconfined\n  \
             on_run proc(run: afkd.Run) {{\n    \
             model := \"claude-sonnet-5 — 日本\"\n    \
             writer := claude.agent(model=model)\n    \
             plain := claude.agent(model=\"haiku\")\n    \
             _ = ask writer(\"one line\")\n    _ = ask plain(\"another\")\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let mut refs = ReachableRefs::default();
        let mut seen_workflows = Vec::new();
        for body in service.bodies() {
            let within = Within::service(&config, service);
            collect_reachable_refs(body, within, &mut refs, &mut seen_workflows);
        }
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        let both = ["nightly::on_run::plain", "nightly::on_run::writer"];
        assert_eq!(sorted(refs.agents), both);
        assert_eq!(sorted(refs.used_agents), both);
        let def = effective_def(&config, service);
        let agents: Vec<&str> = def.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(agents, both);
    }

    /// §9.8: a proc an agent may call as a tool is reached, so the drift snapshot closes
    /// over it: a declared agent's, a local agent's and a call's, a bound one's included,
    /// and the procs a tool proc calls in turn.
    #[test]
    fn a_proc_an_agent_calls_as_a_tool_is_reached() {
        let config = load_src(&format!(
            "{}; import \"ai:claude\"; import \"std:io\"; import \"std:fn\"\n\n\
             /// Lints.\n///\n/// Returns whether it passed.\n\
             lint :: proc() -> bool {{\n  return deep()\n}}\n\n\
             deep :: proc() -> bool {{\n  return true\n}}\n\n\
             /// Tests one target — 日本.\n///\n/// Parameters:\n///   name : The target.\n///\n\
             /// Returns whether it passed.\n\
             verify :: proc(name: str) -> bool {{\n  return name == \"all\"\n}}\n\n\
             /// Says a word.\n///\n/// Parameters:\n///   card : The card.\n\
             ///   word : The word.\n\
             say :: proc(card: str, word: str) {{\n  io.println(\"#{{card}}#{{word}}\")\n}}\n\n\
             unused :: proc() {{\n  io.println(\"never\")\n}}\n\n\
             coder :: agent(claude) {{ tools lint }}\n\n\
             nightly :: service(interval) {{\n  every 1h\n  jail unconfined\n  \
             on_run proc(run: afkd.Run) {{\n    \
             _ = ask coder(\"one line\")\n    \
             local := claude.agent(tools=[ verify ])\n    \
             _ = ask local(\"another\", tools=[ fn.partial(say, card=\"c-1\") ])\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let def = effective_def(&config, service);
        let procs: Vec<&str> = def.workflows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(procs, ["deep", "lint", "say", "verify"]);
    }

    /// §9.3: a proc called only for a setting a call to an agent sets for itself is
    /// reached, so the drift snapshot closes over it.
    #[test]
    fn a_proc_a_call_sets_a_setting_with_is_reached() {
        let config = load_src(&format!(
            "{}; import \"ai:claude\"\n\n\
             coder :: agent(claude) {{ model \"haiku\" }}\n\n\
             pick :: proc() -> str {{\n  return \"claude-sonnet-5 — 日本\"\n}}\n\n\
             slow :: proc() -> duration {{\n  return 2h\n}}\n\n\
             nightly :: service(interval) {{\n  every 1h\n  jail unconfined\n  \
             on_run proc(run: afkd.Run) {{\n    \
             _ = ask coder(\"one line\", model=pick(), timeout=slow())\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let mut refs = ReachableRefs::default();
        let mut seen_workflows = Vec::new();
        for body in service.bodies() {
            let within = Within::service(&config, service);
            collect_reachable_refs(body, within, &mut refs, &mut seen_workflows);
        }
        refs.workflows.sort();
        assert_eq!(refs.workflows, ["pick", "slow"]);
        assert_eq!(refs.used_agents, ["coder"]);
    }

    // --- ADR-0028 cold reload: pure reconcile + effective-def drift ------------

    /// Builds a config-of-record from `src` (empty recipe map — `reconcile` reads only
    /// the config + the running set).
    fn cor(src: &str) -> ConfigOfRecord {
        ConfigOfRecord {
            config: load_src(src),
            ..Default::default()
        }
    }

    /// A running set from the given names.
    fn running(names: &[&str]) -> HashSet<String> {
        names.iter().map(ToString::to_string).collect()
    }

    /// [`super::reconcile`] under the **production** schema — the one the run backend passes.
    /// Shadows the glob import, so the rows below stay about reconcile rather than about the
    /// declaration seam (`reconcile_matrix` carries the tests that are).
    fn reconcile(old: &ConfigOfRecord, new: &Config, running: &HashSet<String>) -> Reconcile {
        super::reconcile(old, new, running, &crate::factories::BuiltinSchema)
    }

    #[test]
    fn reconcile_puts_each_id_in_its_bucket() {
        // ADR-0028's four cases by membership — in old, in new, running — plus the drift
        // verdicts. A brand-new id is `added` (inserted as Stopped); one present in both is
        // `replaced`. A removed id splits on whether it runs: running (a Starting/Stopping
        // badge included, by membership) is `orphaned` and kept running, not running is
        // `dropped` — the two are the mutually-exclusive split of "removed". A returning id
        // still running as an orphan is `adopted`, never `added`, so no duplicate is
        // inserted. An edit to a service's body is `changed` whatever its run state, and
        // `stale` only while it runs. ADR-0047: a changed `instances` count is a change to the
        // one service it is on, `bosse.0` — no reconcile code knows `instances`, and the pool's
        // copies are the controller's — and since the count is part of its definition the
        // service is `changed`; `1→2` is the one count change that renames (reference §10.6).
        // ADR-0043: `autostart` is initial-state-only, so flipping it on a running service is a
        // `changed` replace that is not stale and issues no stop.
        let count = |n: usize| program(&[service("bosse", &format!("  instances n({n})\n"), "x")]);
        let autostart = |on: bool| program(&[service("web", &format!("  autostart {on}\n"), "x")]);
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(ToString::to_string).collect() };
        // Every bucket, sorted, so a row states the whole verdict and an id that strays into
        // a second bucket reds.
        let buckets = |r: Reconcile| {
            let mut all = [
                ("added", r.added),
                ("replaced", r.replaced),
                ("orphaned", r.orphaned),
                ("dropped", r.dropped),
                ("adopted", r.adopted),
                ("changed", r.changed),
                ("stale", r.stale),
            ];
            for (_, names) in &mut all {
                names.sort();
            }
            all
        };
        let want = |set: Vec<(&'static str, Vec<String>)>| {
            let mut all: [(&str, Vec<String>); 7] = [
                ("added", vec![]),
                ("replaced", vec![]),
                ("orphaned", vec![]),
                ("dropped", vec![]),
                ("adopted", vec![]),
                ("changed", vec![]),
                ("stale", vec![]),
            ];
            for (bucket, names) in set {
                all.iter_mut()
                    .find(|(b, _)| *b == bucket)
                    .expect("a bucket")
                    .1 = names;
            }
            all
        };
        let ab = services(&[("a", "x"), ("b", "y")]);
        let a = services(&[("a", "x")]);
        for (label, old, new, live, expected) in [
            (
                "a new id",
                a.clone(),
                ab.clone(),
                &["a"][..],
                want(vec![("added", names(&["b"])), ("replaced", names(&["a"]))]),
            ),
            (
                "an unchanged running id",
                a.clone(),
                a.clone(),
                &["a"],
                want(vec![("replaced", names(&["a"]))]),
            ),
            (
                "an edited running id",
                a.clone(),
                services(&[("a", "EDITED")]),
                &["a"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("changed", names(&["a"])),
                    ("stale", names(&["a"])),
                ]),
            ),
            (
                "an edited stopped id",
                a.clone(),
                services(&[("a", "EDITED")]),
                &[],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("changed", names(&["a"])),
                ]),
            ),
            (
                "a removed running id",
                ab.clone(),
                a.clone(),
                &["a", "b"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("orphaned", names(&["b"])),
                ]),
            ),
            (
                "a removed stopped id",
                ab.clone(),
                a.clone(),
                &["a"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("dropped", names(&["b"])),
                ]),
            ),
            (
                "a removed id mid-transition",
                a.clone(),
                services(&[("z", "y")]),
                &["a"],
                want(vec![("added", names(&["z"])), ("orphaned", names(&["a"]))]),
            ),
            // With no stashed baseline the running instance is presumed to predate the
            // re-added definition, so the adopt is changed and stale too.
            (
                "a returning running id",
                a.clone(),
                ab.clone(),
                &["a", "b"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("adopted", names(&["b"])),
                    ("changed", names(&["b"])),
                    ("stale", names(&["b"])),
                ]),
            ),
            (
                "instances n(4) → n(6)",
                count(4),
                count(6),
                &[],
                want(vec![
                    ("replaced", names(&["bosse.0"])),
                    ("changed", names(&["bosse.0"])),
                ]),
            ),
            (
                "instances n(6) → n(3)",
                count(6),
                count(3),
                &[],
                want(vec![
                    ("replaced", names(&["bosse.0"])),
                    ("changed", names(&["bosse.0"])),
                ]),
            ),
            (
                "instances n(1) → n(2)",
                count(1),
                count(2),
                &[],
                want(vec![
                    ("added", names(&["bosse.0"])),
                    ("dropped", names(&["bosse"])),
                ]),
            ),
            (
                "instances n(2) → n(1)",
                count(2),
                count(1),
                &[],
                want(vec![
                    ("added", names(&["bosse"])),
                    ("dropped", names(&["bosse.0"])),
                ]),
            ),
            (
                "autostart flipped on a running service",
                autostart(true),
                autostart(false),
                &["web"],
                want(vec![
                    ("replaced", names(&["web"])),
                    ("changed", names(&["web"])),
                ]),
            ),
        ] {
            let r = reconcile(&cor(&old), &load_src(&new), &running(live));
            assert_eq!(buckets(r), expected, "{label}");
        }
    }

    #[test]
    fn a_live_auto_ephemeral_lands_in_no_bucket_but_a_configured_one_is_adopted() {
        // ADR-0047 `auto`: a pool's grown copy runs under a name **no config mentions**,
        // and every reconcile bucket is iterated over config names — so an unrelated
        // reload can never report it as added, changed, orphaned or dropped. That is why
        // the reload needs no running-set subtraction: there is nothing to subtract.
        //
        // The companion fact, in the same test, is what makes that non-vacuous: put the
        // same name **in** the new config (a copy the server asked a joined machine for, which
        // its placement adds) and it does land — as `adopted` + `changed` + `stale`, restarted
        // on its new recipe once its run ends, never as `added`. A subtraction would convert
        // that honest verdict into a bogus `added`, which then narrates "added service
        // `bosse.1` (started)" about a running one.
        let auto = service("bosse", "  instances n(10)\n", "x");
        let old = cor(&program(std::slice::from_ref(&auto)));
        let live = running(&["bosse.0", "bosse.1"]);

        let unrelated = load_src(&program(&[auto.clone(), service("other", "", "y")]));
        let r = reconcile(&old, &unrelated, &live);
        for (bucket, names) in [
            ("added", &r.added),
            ("orphaned", &r.orphaned),
            ("dropped", &r.dropped),
            ("adopted", &r.adopted),
            ("stale", &r.stale),
            ("changed", &r.changed),
            ("replaced", &r.replaced),
        ] {
            assert!(
                !names.iter().any(|n| n == "bosse.1"),
                "a live ephemeral must be in no bucket, found it in `{bucket}`: {names:?}",
            );
        }

        // The companion: the same running name, now configured.
        let fixed = cor(&program(std::slice::from_ref(&auto)));
        let mut two = load_src(&program(&[auto]));
        let mut asked = two.services[0].clone();
        asked.name = "bosse.1".to_owned();
        asked.pool = None;
        asked.autostart = false;
        two.services.push(asked);
        let r = reconcile(&fixed, &two, &live);
        assert!(r.adopted.contains(&"bosse.1".to_owned()), "{:?}", r.adopted);
        assert!(r.stale.contains(&"bosse.1".to_owned()), "{:?}", r.stale);
        assert!(r.changed.contains(&"bosse.1".to_owned()), "{:?}", r.changed);
        assert!(
            !r.added.contains(&"bosse.1".to_owned()),
            "a running copy is never `added`: {:?}",
            r.added,
        );
    }

    /// The config-of-record a successful reload installs: the new config plus the stash
    /// `reconcile` handed back. Models the caller's wholesale swap (`reload_now`), which is
    /// what makes the stash lifecycle observable across a sequence of reloads.
    fn swap(new: Config, result: Reconcile) -> ConfigOfRecord {
        ConfigOfRecord {
            config: new,
            orphan_defs: Arc::new(OrphanStash::new(result.orphan_defs)),
            ..ConfigOfRecord::default()
        }
    }

    /// `a` alone, and `a` beside `b` — the two configs the stash tests reload between,
    /// orphaning `b` and (maybe) re-adopting it.
    fn only_a() -> String {
        services(&[("a", "x")])
    }

    fn a_and_b() -> String {
        services(&[("a", "x"), ("b", "y")])
    }

    /// The reload that orphans a still-running `b`, and the cor it installs: the stash now
    /// holds `b`'s effective def, snapshotted against the config that still defined it.
    fn orphan_b() -> ConfigOfRecord {
        let old = cor(&a_and_b());
        let r = reconcile(&old, &load_src(&only_a()), &running(&["a", "b"]));
        assert_eq!(r.orphaned, vec!["b"]);
        // The stash is canonical by design, so it is read against the canonical OLD config.
        let old_config = canonical(&old.config, &crate::factories::BuiltinSchema);
        let b = old_config
            .services
            .iter()
            .find(|s| s.name == "b")
            .expect("the fixture defines `b`");
        assert_eq!(
            r.orphan_defs.get("b"),
            Some(&effective_def(&old_config, b)),
            "orphaning stashes the def from the OLD config, before the swap"
        );
        swap(load_src(&only_a()), r)
    }

    #[test]
    fn reconcile_drops_the_stashed_def_when_the_id_is_adopted() {
        // The stash answers one question, once: the adopt that reads it consumes it, so a
        // later orphan/adopt cycle starts from a fresh baseline rather than a stale one.
        let mid = orphan_b();
        let r = reconcile(&mid, &load_src(&a_and_b()), &running(&["a", "b"]));
        assert_eq!(r.adopted, vec!["b"]);
        assert!(
            r.orphan_defs.is_empty(),
            "an adopted id's stashed def is dropped: {:?}",
            r.orphan_defs.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn reconcile_drops_a_dead_orphans_stashed_def() {
        // The orphan's instance died (a stop, or a crash — which emits no stop edge, so the
        // next reload is the only place it can be noticed): its entry goes, and no number of
        // further reloads brings it back. The "no unbounded growth" half of the invariant.
        let mut current = orphan_b();
        for _ in 0..3 {
            let r = reconcile(&current, &load_src(&only_a()), &running(&["a"]));
            assert!(
                r.orphan_defs.is_empty(),
                "a dead orphan's stashed def must not survive a reload"
            );
            current = swap(load_src(&only_a()), r);
        }

        // A *persistent* orphan — absent from both configs, still running — is not a leak:
        // it keeps exactly its one entry, the baseline a later adopt still has to compare
        // against. Reloading the same config repeatedly never accretes a second.
        let mut current = orphan_b();
        for _ in 0..3 {
            let r = reconcile(&current, &load_src(&only_a()), &running(&["a", "b"]));
            assert_eq!(
                r.orphan_defs.keys().collect::<Vec<_>>(),
                vec!["b"],
                "a still-running orphan keeps exactly its stashed def"
            );
            current = swap(load_src(&only_a()), r);
        }
    }

    #[test]
    fn a_reload_after_a_stop_edge_drop_is_a_no_op_for_that_name() {
        // The host releases a stopped orphan's stash entry on its stop edge (its
        // half is asserted in `host.rs`), so a reload that comes later has nothing left to
        // prune — and, being in neither config and in no running set, the name lands in no
        // bucket at all: no double-drop, no resurrection.
        let mid = orphan_b();
        assert!(
            mid.orphan_defs.release("b"),
            "the stop edge releases the live orphan's entry"
        );
        assert!(
            !mid.orphan_defs.release("b"),
            "a second stop edge for the same name releases nothing"
        );

        let r = reconcile(&mid, &load_src(&only_a()), &running(&["a"]));
        for (bucket, names) in [
            ("added", &r.added),
            ("replaced", &r.replaced),
            ("orphaned", &r.orphaned),
            ("dropped", &r.dropped),
            ("adopted", &r.adopted),
            ("stale", &r.stale),
            ("changed", &r.changed),
        ] {
            assert!(
                !names.iter().any(|n| n == "b"),
                "the dropped orphan must not reappear in `{bucket}`: {names:?}"
            );
        }
        assert!(
            r.orphan_defs.is_empty(),
            "the released entry is not re-added by the reload: {:?}",
            r.orphan_defs.keys().collect::<Vec<_>>()
        );

        // And a config that names it again re-adds it **fresh** — never adopting the dead
        // instance, since the name is no longer running.
        let after = swap(load_src(&only_a()), r);
        let back = reconcile(&after, &load_src(&a_and_b()), &running(&["a"]));
        assert_eq!(
            back.added,
            vec!["b"],
            "a returning id is added, not adopted"
        );
        assert!(
            back.adopted.is_empty(),
            "there is no live orphan left to adopt"
        );
    }

    /// The stash holding `b`'s def, as a reload's reconcile hands it to `install`.
    fn stash_of_b() -> HashMap<String, EffectiveDef> {
        orphan_b().orphan_defs.snapshot()
    }

    #[test]
    fn a_release_that_misses_after_the_running_read_keeps_the_name_out_of_the_stash() {
        let stash = OrphanStash::default();
        stash.read_running(|| ());
        assert!(!stash.release("b"), "no entry yet, so nothing to drop");
        let settled = stash.install(stash_of_b());
        assert_eq!(settled, vec!["b"], "the marked name is handed back");
        assert!(
            stash.snapshot().is_empty(),
            "a marked name is not stashed: {:?}",
            stash.snapshot().keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_release_after_the_install_finds_the_entry_so_one_side_drops() {
        let stash = OrphanStash::default();
        stash.read_running(|| ());
        let settled = stash.install(stash_of_b());
        assert!(settled.is_empty(), "no stop edge came first: {settled:?}");
        assert!(
            stash.release("b"),
            "the entry is there, the stop edge drops"
        );
        assert!(!stash.release("b"), "and only once");
    }

    #[test]
    fn an_unmark_after_a_miss_lets_the_install_stash_the_name() {
        let stash = OrphanStash::default();
        stash.read_running(|| ());
        assert!(!stash.release("b"));
        stash.unmark("b");
        assert_eq!(stash.install(stash_of_b()), Vec::<String>::new());
        assert!(stash.snapshot().contains_key("b"), "re-armed, so stashed");
    }

    #[test]
    fn a_later_running_read_clears_a_stale_mark() {
        let stash = OrphanStash::default();
        assert!(!stash.release("b"));
        stash.read_running(|| ());
        assert_eq!(stash.install(stash_of_b()), Vec::<String>::new());
        assert!(stash.snapshot().contains_key("b"));
    }

    #[test]
    fn an_install_clears_the_marks() {
        let stash = OrphanStash::default();
        stash.read_running(|| ());
        assert!(!stash.release("b"));
        assert_eq!(stash.install(stash_of_b()), vec!["b"]);
        assert!(
            stash.install(stash_of_b()).is_empty(),
            "the mark is spent by the first install"
        );
    }

    #[test]
    fn the_running_read_waits_for_a_stop_edge_held_whole() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let stash = Arc::new(OrphanStash::default());
        let edge_done = Arc::new(AtomicBool::new(false));
        let guard = stash.stop_edge();
        let reader = {
            let (stash, edge_done) = (Arc::clone(&stash), Arc::clone(&edge_done));
            std::thread::spawn(move || stash.read_running(|| edge_done.load(Ordering::SeqCst)))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        edge_done.store(true, Ordering::SeqCst);
        drop(guard);
        assert!(
            reader.join().expect("the reader thread ran"),
            "the running read returned before the stop edge finished"
        );
    }
}
