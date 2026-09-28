//! Named-constant resolution: the post-merge `const`/`@` substitution pass
//! (ADR-0051).
//!
//! A `const NAME value…` directive binds a name to a value; a `@` reference
//! (bare `@NAME` at a value position, `@{NAME}` inside a string, `@@{` an escape)
//! substitutes it back. Resolution is a **post-merge** pass — it runs after
//! [`crate::resolve`] has walked the whole include graph into one [`RawConfig`]
//! and before [`crate::validate`] lowers it — because the namespace is global, so
//! no complete const set exists until the walk finishes.
//!
//! The name space is flat but **scoped** (ADR-0072 §3): a definition may be named
//! `ns::NAME`, and an unqualified reference written *inside* a namespaced definition
//! resolves **local-first** — `ns::NAME` when that const/map is declared, else the
//! bare global `NAME`. A qualified `@ns::NAME` reference names exactly that const,
//! with no fallback. "Inside" means the namespace of the definition whose *text* is
//! being substituted: a `const foo::A "@{B}"` resolves `B` in `foo` no matter who
//! reads `foo::A`. The price, recorded in ADR-0072's *Consequences*: adding `ns::X`
//! captures every unqualified `X` inside `ns`, and there is no spelling for "the
//! global `X`" from in there.
//!
//! The namespace is global but **not** order-free at the usage surface: a
//! config-body reference (a service / workflow / agent / sandbox / bind / top /
//! runs_dir) to a `const` declared **later in merged order** is a hard
//! [`ConfigError::ConstReferencedBeforeDeclared`] (ADR-0051, the analog of the
//! ADR-0061 §7 `map` rule). "Merged order" is the whole include graph flattened, so
//! a const in a sibling spliced *before* the use still resolves. The **definition**
//! surface stays order-free: a `const` may reference a later `const`, and a `map`
//! value a later `const` — only a body reference is direction-checked, which is what
//! keeps mutual-cycle detection ([`ConfigError::ConstCycle`]) intact.
//!
//! The pass has three phases:
//! 1. **Collect + dedup** every `const` into a name → definition map; a repeated
//!    name is a [`ConfigError::DuplicateConst`].
//! 2. **Resolve consts to a fixpoint** — a DFS that substitutes each const's own
//!    references against the others, memoized, detecting cycles
//!    ([`ConfigError::ConstCycle`]) precisely with a resolution stack.
//! 3. **Substitute the merged tree** — walk every stringly-typed leaf of the
//!    services, workflows, agents, and sandboxes, splicing references and
//!    recording [`ConfigError::UndefinedConst`] / [`ConfigError::ConstNotScalar`]
//!    as it goes.
//!
//! Substitution is **textual at the atom level** (ADR-0051): a whole `@NAME`
//! splices the const's resolved atoms (a scalar is a length-1 splice, a list
//! flattens), and `@{NAME}` interpolates a scalar's text into a string. The
//! resulting atoms are re-parsed by the same downstream typed reader, so "type
//! preserved" falls out for free — there is no typed const store.
//!
//! One reference names the environment rather than a const: `@{env:NAME}`
//! (ADR-0056). It resolves through the injected [`EnvLookup`], never `std::env`
//! directly, so the pass stays a pure function of the tree plus one declared
//! input. An unset **or empty** variable is a [`ConfigError::UndefinedEnv`], not
//! an empty interpolation — a credential that failed to load must fault at
//! `validate`, not authenticate as nobody at the first poll. There is no
//! `$VAR` form and there will not be: `$` in a config value belongs to the shell
//! that runs a `run_cmd` and to the agent that reads a `prompt`, both of which
//! expand it long after this pass has finished.
//!
//! A **second** reserved namespace, `@{run:…}` (ADR-0064), names the finishing
//! run's facts (duration/cost/turns) in a lifecycle comment. Unlike `env:`, this
//! pass resolves it to nothing: it leaves the reference **literal** and neither
//! resolves nor faults on it. The pass is vendor-blind (ADR-0006) — it walks an
//! opaque `SettingsTree` and cannot tell an `on_claim` comment from an `on_done`
//! one — so the vendor settings parser owns the reference's legality and the vendor
//! dispatch substitutes it at run end (`afkd_engine::run_ref`).
//!
//! Two entry points share the core, mirroring [`crate::resolve`]'s two load
//! paths: [`resolve`] (first fault, the run path) and [`resolve_collecting`]
//! (gather all, behind `validate`). Both mutate the tree in place; the run path
//! discards the tree on its first `Err`, so the best-effort partial substitution
//! it leaves behind is never observed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::env::EnvLookup;
use crate::error::ConfigError;
use crate::model::{Guard, LifecycleTarget, Prompt, Step};
use crate::namespace::{self, fold_name, scope_chain};
use crate::raw::RawConfig;
use crate::report::Finding;
use crate::settings::{SettingsTree, SettingsValue};
use crate::suggest;

/// Resolve `const` references across `raw`, returning the **first** fault (the
/// run path). Phase order — duplicate → cycle → undefined/not-scalar — is the
/// discovery order [`resolve_collecting`] appends in, so the first collected
/// finding is the first fault a short-circuiting walk would hit.
pub(crate) fn resolve(raw: &mut RawConfig, env: &dyn EnvLookup) -> Result<(), ConfigError> {
    match resolve_collecting(raw, env).into_iter().next() {
        Some(finding) => Err(finding.error),
        None => Ok(()),
    }
}

/// Resolve `const` references across `raw`, gathering **every** fault as a
/// [`Finding`] located at the file the reference (or const) lives in. Best-effort:
/// an unresolved reference is left literal so the walk continues and the semantic
/// pass can co-report its own findings.
pub(crate) fn resolve_collecting(raw: &mut RawConfig, env: &dyn EnvLookup) -> Vec<Finding> {
    let mut errors: Vec<Finding> = Vec::new();

    // Phase 1: collect + dedup.
    let (defs, canon) = collect_defs(raw, &mut errors);
    // The defined names, for `did you mean …?` suggestions on an undefined ref.
    let names: Vec<&str> = defs.keys().map(String::as_str).collect();
    // The namespace *nodes* some `const` / some `map` declares (ADR-0072 §8): a
    // qualified `@ns::…` reference is `UnknownNamespace` from its first prefix that
    // is not a member of the matching per-kind registry (ADR-0073 §3). Kind-scoped,
    // exactly as step 2's sandbox/service registries — `foo` may host a const yet no
    // map. **Prefix-closed** (`namespace::prefixes`), because an intermediate
    // namespace is a real node even when it holds no def directly: with only
    // `const a::b::X`, both `a` and `a::b` exist. At depth ≤ 1 a path has no proper
    // prefixes, so the closure is the identity and one-level configs are unaffected.
    // Owned (not borrowed from `raw`) so the sets coexist with phase 3's `&mut raw`
    // walk, exactly as `collect_maps` snapshots the map namespace.
    // Held as a `Canon` rather than a set: a namespace is a name, so membership is
    // judged folded, while the *hint* a blamed prefix earns must be a declared literal.
    // First declaration wins per folded rung — deterministic in merged order, and
    // cosmetic: unlike a definition namespace (which `validate::check_namespace_case`
    // rejects two spellings of), a const or map namespace draws no dashboard tree, so
    // `const Afkd::A` beside `const afkd::B` is a legal config.
    let const_namespaces: Canon = fold_index(
        raw.consts
            .iter()
            .flat_map(|c| namespace::prefixes(&c.item.namespace)),
    );
    let map_namespaces: Canon = fold_index(
        raw.maps
            .iter()
            .flat_map(|m| namespace::prefixes(&m.item.namespace)),
    );
    // Each const's declaration point in merged order (first occurrence wins on a
    // duplicate name, matching `collect_defs`), so phase 3 can reject a body reference
    // that precedes it.
    let decl_order = collect_decl_order(raw);

    // Snapshot the `@{MAP:key}` namespace (ADR-0061 §5) before phase 3 takes `&mut
    // raw`: the resolver borrows this owned data, never `raw`, so it coexists with the
    // mutable tree walk. Phase-2 `DefResolver` is untouched — const-position map refs
    // are out of scope (a `@{MAP:key}` in a `const` value stays `UndefinedConst`).
    let map_data = collect_maps(raw);

    // Phase 2: resolve every const to its `@`-free atoms (or mark it cyclic).
    let (resolved, cyclic) =
        resolve_defs(&defs, &names, &const_namespaces, &canon, env, &mut errors);

    // Phase 3: substitute the merged tree.
    let mut resolver = MapResolver {
        resolved: &resolved,
        cyclic: &cyclic,
        env,
        maps: &map_data,
        decl_order: &decl_order,
        const_namespaces: &const_namespaces,
        map_namespaces: &map_namespaces,
        declared: &canon,
        resolving: HashSet::new(),
    };
    substitute_tree(raw, &mut resolver, &names, &mut errors);

    errors
}

/// A name registry's **fold index**: every declared name's folded spelling
/// ([`namespace::fold_name`]) mapped to the literal it was declared with.
///
/// Case is not part of a name's identity, but every registry here stays keyed on the
/// **declared literal** — `defs`, `resolved`, `decl_order`, `maps`, the cycle stack —
/// so no diagnostic can ever print a folded key: `ConstCycle` names the const as
/// written, `BeforeDeclared` and `UndefinedMapKey` likewise. The fold lives out here
/// instead, as the oracle a lookup asks: probe folded, get the literal back, key
/// everything downstream on that.
type Canon = HashMap<String, String>;

/// A collected `const` definition: its raw atom run and its origin.
struct ConstDef {
    /// The raw, pre-substitution atoms written as the value.
    atoms: Vec<String>,
    /// Source line of the `const` keyword.
    line: usize,
    /// The file the const was defined in.
    file: PathBuf,
    /// The namespace the const was declared in (empty = global), so its own value's
    /// unqualified references resolve local-first in it (ADR-0072 §3).
    namespace: String,
}

/// The source location a substitution fault is attributed to.
struct Site {
    /// The file the reference lives in.
    file: PathBuf,
    /// The line the reference lives on (the enclosing construct's line when the
    /// leaf carries none of its own).
    line: usize,
    /// The namespace of the definition whose text is being substituted (empty =
    /// global). An unqualified reference in that text resolves `scope::NAME` first,
    /// then the bare global `NAME` (ADR-0072 §3).
    scope: String,
    /// The merged order of the construct the reference lives in, when the reference is
    /// on the **usage** surface (a config body). `Some(n)` = a body reference,
    /// direction-checked against a const's declaration order; `None` = a
    /// definition-side reference (a `const` value or a `map` entry value), which stays
    /// order-free.
    order: Option<usize>,
}

/// Phase 1: collect every `const` into a name → definition map plus its [`Canon`],
/// keeping the first definition of a duplicated name and recording each repeat as a
/// [`ConfigError::DuplicateConst`] located at the repeat's file.
///
/// "Duplicated" is judged **folded**: a const name is a name, so `const foo::PROMPTS`
/// and `const foo::prompts` are one const and the second is the repeat. The fault
/// carries both authored spellings.
fn collect_defs(raw: &RawConfig, errors: &mut Vec<Finding>) -> (HashMap<String, ConstDef>, Canon) {
    let mut defs: HashMap<String, ConstDef> = HashMap::new();
    let mut canon: Canon = HashMap::new();
    for located in &raw.consts {
        let c = &located.item;
        match canon.get(&fold_name(&c.name)) {
            None => {
                canon.insert(fold_name(&c.name), c.name.clone());
                defs.insert(
                    c.name.clone(),
                    ConstDef {
                        atoms: c.atoms.clone(),
                        line: c.line,
                        file: located.file.clone(),
                        namespace: c.namespace.clone(),
                    },
                );
            }
            Some(first_name) => {
                // The first definition is keyed by its own literal, so the canon hit
                // always finds it.
                let first = &defs[first_name];
                errors.push(Finding {
                    file: located.file.clone(),
                    error: ConfigError::DuplicateConst {
                        name: c.name.clone(),
                        first_name: first_name.clone(),
                        first_line: first.line,
                        second_line: c.line,
                    },
                });
            }
        }
    }
    (defs, canon)
}

/// Each const's declaration point in **merged order**, first occurrence winning on a
/// duplicate name (matching [`collect_defs`], which keeps the first def). Phase 3
/// reads it to reject a body reference at an *earlier* order than the const's — the
/// declare-before-use rule (ADR-0051).
fn collect_decl_order(raw: &RawConfig) -> HashMap<String, usize> {
    let mut order: HashMap<String, usize> = HashMap::new();
    for located in &raw.consts {
        order
            .entry(located.item.name.clone())
            .or_insert(located.order);
    }
    order
}

/// The full key an unqualified `name` resolves to from `scope` — ADR-0073 §2's
/// outward walk made concrete: the nearest enclosing namespace `declared` knows
/// `name` in, trying `scope` itself, then each shorter prefix, then the global
/// `name` (see [`scope_chain`]). Called **only** on a [`NsForm::Plain`] name; a
/// qualified `ns::NAME` is already its own key and never falls back (§2: a
/// qualified reference is absolute).
///
/// Membership is judged against the **declared** set, never the *resolved* one: a
/// local const that turned out cyclic still captures (and stays literal) rather than
/// falling through to a global of the same name. From global scope the function is
/// the identity, which is what makes this a provable no-op for a namespace-free
/// config.
///
/// `declared` is a [`Canon`] probe: it takes the candidate key and answers the
/// **declared literal** it names, or `None`. That is what lets an unqualified `@PROMPTS`
/// inside `service Afkd::Develop` reach `const afkd::PROMPTS` — the walk asks folded and
/// is answered with the spelling every downstream registry is keyed on. A miss at every
/// rung falls through to the written name, exactly as before, so the caller's own lookup
/// is what decides `Undefined`.
fn local_first(name: &str, scope: &str, declared: impl Fn(&str) -> Option<String>) -> String {
    scope_chain(scope)
        .map(|p| {
            if p.is_empty() {
                name.to_string()
            } else {
                format!("{p}::{name}")
            }
        })
        .find_map(|key| declared(&key))
        .unwrap_or_else(|| name.to_string())
}

/// Phase 2: resolve every const to its `@`-free atoms, returning the resolved map
/// and the set of names that turned out to be part of a cycle (so phase 3 can
/// leave references to them literal without re-reporting).
fn resolve_defs(
    defs: &HashMap<String, ConstDef>,
    names: &[&str],
    const_namespaces: &Canon,
    canon: &Canon,
    env: &dyn EnvLookup,
    errors: &mut Vec<Finding>,
) -> (HashMap<String, Vec<String>>, HashSet<String>) {
    let mut resolver = DefResolver {
        defs,
        resolved: HashMap::new(),
        stack: Vec::new(),
        cyclic: HashSet::new(),
        const_namespaces,
        canon,
        env,
    };
    // Resolving is memoized and order-independent, so simply touching every name
    // fully populates the map (a name a later const depends on resolves on demand).
    // Each key already **is** a full literal, so the seed goes straight to
    // `ensure_def` — there is no unqualified name to scope-resolve here.
    for name in defs.keys() {
        resolver.ensure_def(name, names, errors);
    }
    (resolver.resolved, resolver.cyclic)
}

/// The `@{env:…}` prefix marking a reference to the environment rather than to a
/// const. A const name may not contain `:` (the grammar's `expect_name`), so the
/// two namespaces cannot collide.
const ENV_PREFIX: &str = "env:";

/// The `@{run:…}` prefix marking a reference to the finishing run's facts
/// (ADR-0064) — the **second** reserved namespace after `env:`. Unlike `env:`, this
/// pass resolves it to **nothing**: it is a deliberately-deferred, two-layer form.
/// The pass is vendor-blind (ADR-0006) and cannot tell an `on_claim` comment from an
/// `on_done` one, so it leaves `@{run:…}` literal and neither resolves nor faults on
/// it; the vendor settings parser owns its legality and the vendor dispatch
/// substitutes it at run end (`afkd_engine::run_ref`).
const RUN_PREFIX: &str = "run:";

/// The outcome of looking a const name up during substitution.
enum Lookup {
    /// The name resolves to these `@`-free atoms.
    Found(Vec<String>),
    /// No const of this name exists.
    Undefined,
    /// An `@{env:NAME}` reference whose variable is unset or empty. Distinct from
    /// [`Lookup::Undefined`] so the fault names the environment, not a typo'd const.
    UndefinedEnv(String),
    /// A `@{MAP:key}` reference (ADR-0061 §5) whose map is defined but does not hold
    /// `key`. Distinct from [`Lookup::Undefined`] so the fault names the *map* (and
    /// carries a did-you-mean against that map's keys), not a typo'd const. Never
    /// raised for a `map env` key absent from the map — that falls through to the real
    /// environment (map first, then env).
    UndefinedMapKey {
        /// The map the lookup missed in.
        map: String,
        /// The absent key.
        key: String,
        /// The nearest defined key of `map`, when `key` is a plausible typo.
        suggestion: Option<String>,
    },
    /// The name is part of an already-reported reference cycle.
    Cycle,
    /// A qualified `@ns::…` reference (ADR-0072 §8) whose leading namespace segment
    /// no definition of the resolved kind declares. Kind-scoped: `kind` is `"const"`
    /// for a `@ns::NAME` reference, `"map"` for a `@{ns::MAP:key}` one — the same
    /// per-kind registry step 2 uses for sandbox/service. Distinct from
    /// [`Lookup::Undefined`] (a known namespace missing the name), so the fault names
    /// the *namespace*, not a typo'd const/map.
    UnknownNamespace {
        /// The registry judged: `"const"` or `"map"`.
        kind: &'static str,
        /// The unresolved namespace path: the first prefix (of the path before the
        /// last `::`) that names no node (ADR-0073 §3).
        namespace: String,
        /// The bare name written after the `::` (the const name, or the map name).
        name: String,
        /// The nearest sibling namespace of `kind`, when `namespace` is a plausible
        /// typo (ADR-0072 §8, ADR-0073 §3/§4). A namespace-only hint, never a whole
        /// `ns::name`.
        suggestion: Option<String>,
    },
    /// A `@{run:…}` reference to the finishing run's facts (ADR-0064) — a **reserved**
    /// namespace this pass deliberately leaves literal (like [`Lookup::Cycle`]'s
    /// literal survival, but never faulted). It is resolved downstream by the vendor
    /// dispatch against the run's `RunFacts` (`afkd_engine::run_ref`), not here; the
    /// vendor settings parser owns its legality (a claim-time reference, an unknown
    /// key). This pass is vendor-blind (ADR-0006) and cannot judge either.
    Reserved,
    /// A **body** reference (usage surface) to a `const` declared later in merged order
    /// — a forward reference and a hard [`ConfigError::ConstReferencedBeforeDeclared`]
    /// (ADR-0051). Only ever raised for a `Some`-order site; a definition-side
    /// reference (order `None`) stays order-free.
    BeforeDeclared {
        /// The **resolved** const the reference bound to — `ns::NAME` when an
        /// unqualified reference was captured by its enclosing namespace (ADR-0072
        /// §3), so the fault names the const actually declared late rather than the
        /// bare spelling. Identical to the written name outside a namespace.
        name: String,
    },
}

/// Resolve `name` as an environment reference when it carries the [`ENV_PREFIX`].
/// Returns `None` for a plain const name, leaving the caller's own lookup to run.
///
/// The value is a **scalar** always: an environment variable is one string, never
/// an atom list, so `@{env:X}` interpolates and a bare `@env:X` is not even a
/// whole-atom reference (`as_ref_name` rejects the `:`).
fn env_lookup(name: &str, env: &dyn EnvLookup) -> Option<Lookup> {
    let var = name.strip_prefix(ENV_PREFIX)?;
    // ADR-0056's one rule, single-layer and load-time: every `@{env:NAME}` resolves
    // against the daemon env here, or faults `UndefinedEnv`. No name is exempt — the
    // run-injected vars (`AFKD_SCRATCH_DIR`, …) are named in a config *value* through
    // `@{run:scratch_dir}` (a `run:` reference the pass leaves literal below), never
    // through `@{env:…}`. A `$AFKD_SCRATCH_DIR` in a `run_cmd` body is the shell's to
    // expand; afkd expands nothing there.
    Some(match env.get(var) {
        Some(value) => Lookup::Found(vec![value]),
        None => Lookup::UndefinedEnv(var.to_string()),
    })
}

/// Resolve `name` as a `@{run:…}` reference (ADR-0064) when it carries the
/// [`RUN_PREFIX`]. Returns [`Lookup::Reserved`] so the reference stays literal and
/// never faults — this pass defers the whole run namespace to the vendor. Returns
/// `None` for a plain const name, leaving the caller's own lookup to run.
///
/// Like [`env_lookup`], a `run:` name carries a `:` so it is never a whole-atom
/// reference (`as_ref_name` rejects the `:`); it only ever arrives through `@{…}`
/// interpolation.
fn run_lookup(name: &str) -> Option<Lookup> {
    name.starts_with(RUN_PREFIX).then_some(Lookup::Reserved)
}

/// The `map` namespace the phase-3 resolver reads for `@{MAP:key}` lookups
/// (ADR-0061 §5). Snapshotted out of `raw.maps` **before** [`substitute_tree`]
/// takes `&mut raw`, so the resolver borrows this owned data (the atoms are tiny)
/// and never `raw` — it coexists with the mutable tree walk.
struct MapData {
    /// Map name → its entries, keyed by the **declared literal**. First-occurrence-wins
    /// on a duplicate map name (a duplicate `map` is [`crate::validate`]'s fault, not
    /// this pass's).
    maps: HashMap<String, MapEntries>,
    /// The fold index over `maps`' keys: a map name is a name, so `@{REPOS:k}` reaches
    /// a declared `map repos`. Map **keys** are data, not names, and never fold.
    canon: Canon,
}

impl MapData {
    /// The entries `written` names, folded — plus the declared literal, which is the
    /// spelling a `MissingKey` fault and a cycle key must carry. `None` when no map
    /// folds equal.
    fn resolve(&self, written: &str) -> Option<(&str, &MapEntries)> {
        let literal = self.canon.get(&fold_name(written))?;
        self.maps.get(literal).map(|e| (literal.as_str(), e))
    }
}

/// One map's entries: key → its raw value atoms + the entry's site, plus the key
/// order so a missing-key fault can offer a `suggest::nearest` did-you-mean.
struct MapEntries {
    /// The entries keyed for lookup, each carrying its raw (pre-substitution) value
    /// atoms and the entry's own source site (so a value's fault points at the entry).
    entries: HashMap<String, (Vec<String>, Site)>,
    /// The keys in declaration order, for the did-you-mean candidate set.
    keys: Vec<String>,
}

/// Snapshot the `map` namespace out of `raw`, keeping each map's entries by key.
/// First-occurrence-wins on both a duplicate map name and a duplicate key within a
/// map — each is a `validate`/parse fault this pass does not re-report.
fn collect_maps(raw: &RawConfig) -> MapData {
    let mut maps: HashMap<String, MapEntries> = HashMap::new();
    let mut canon: Canon = HashMap::new();
    for located in &raw.maps {
        let m = &located.item;
        // First-occurrence-wins is judged **folded**, matching the `DuplicateMap` that
        // `validate` raises for the pair — so the map this pass reads is the one the
        // fault names as kept.
        if canon.contains_key(&fold_name(&m.name)) {
            continue;
        }
        canon.insert(fold_name(&m.name), m.name.clone());
        let mut entries: HashMap<String, (Vec<String>, Site)> = HashMap::new();
        let mut keys: Vec<String> = Vec::new();
        for entry in &m.entries {
            if entries.contains_key(&entry.key) {
                continue;
            }
            keys.push(entry.key.clone());
            entries.insert(
                entry.key.clone(),
                (
                    entry.value.clone(),
                    Site {
                        file: located.file.clone(),
                        line: entry.line,
                        // An entry's own value resolves in the *map's* namespace (§3).
                        scope: m.namespace.clone(),
                        // A map entry value is a definition-side reference: order-free.
                        order: None,
                    },
                ),
            );
        }
        maps.insert(m.name.clone(), MapEntries { entries, keys });
    }
    MapData { maps, canon }
}

/// The classification of a `@{name}` reference against the [`MapData`] namespace.
enum MapClass<'a> {
    /// `name` is `<map>:<key>` naming a defined map that holds `key`: the entry's
    /// raw value atoms + its source site.
    Value {
        /// The canonical `map:key` text of the reference, with the map name
        /// **resolved** (`foo::M:k` for a local-first hit inside `foo`) — the
        /// resolver's cycle key, so the same entry reached by an unqualified and a
        /// qualified spelling guards under one name.
        cycle_key: String,
        /// The entry's raw (pre-substitution) value atoms.
        atoms: &'a [String],
        /// The entry's site, so a fault in the value points at the entry's line.
        site: &'a Site,
    },
    /// `name` is `<map>:<key>` naming a defined map (**not** `env`) that lacks `key`.
    MissingKey {
        /// The map the key was missing from.
        map: String,
        /// The absent key.
        key: String,
        /// The nearest defined key of `map`, when `key` is a plausible typo.
        suggestion: Option<String>,
    },
    /// `name` is not a map reference: it has no `:`, names no defined map, or names
    /// `env` with the key absent — the last of which falls through to the real
    /// environment (a `map env` shadow: map first, then env, §5).
    NotAMap,
}

/// Classify `name` against the map namespace, splitting on the first `:` into
/// `<map>:<key>`. A bare const name (no `:`) is [`MapClass::NotAMap`]; a defined
/// `map env` missing its key is too (the env fall-through, §5).
///
/// The written map name resolves **local-first** from `scope` (ADR-0072 §3), so an
/// unqualified `@{M:k}` inside `foo` reads `map foo::M` when it exists. Two
/// invariants survive that step: the `env` fall-through is keyed on the **written**
/// token (so `@{env:X}` inside `foo` still reaches the real environment unless a
/// `map foo::env` holds the key), and a missing-key fault names the **resolved** map
/// — the one actually consulted.
fn classify_map<'a>(maps: &'a MapData, name: &str, scope: &str) -> MapClass<'a> {
    let Some((written, key)) = name.split_once(':') else {
        return MapClass::NotAMap;
    };
    let full = local_first(written, scope, |k| maps.canon.get(&fold_name(k)).cloned());
    let Some(map) = maps.maps.get(&full) else {
        return MapClass::NotAMap;
    };
    if let Some((atoms, site)) = map.entries.get(key) {
        return MapClass::Value {
            cycle_key: format!("{full}:{key}"),
            atoms,
            site,
        };
    }
    // A defined map lacks the key. A `map env` falls through to the real environment
    // (map first, then env); any other map is a hard `UndefinedMapKey`.
    if written == ENV_PREFIX.trim_end_matches(':') {
        return MapClass::NotAMap;
    }
    let candidates: Vec<&str> = map.keys.iter().map(String::as_str).collect();
    MapClass::MissingKey {
        map: full,
        key: key.to_string(),
        suggestion: suggest::nearest(key, &candidates),
    }
}

/// Classify a `@{ns::…}` reference against the map namespace with the namespace
/// already split off (ADR-0072 §9). The analogue of [`classify_map`] for the
/// qualified form: `map_full` is the whole `ns::MAP` name (maps are keyed by their
/// full literal, matching [`collect_maps`]), `key` the surviving single-colon tail.
/// There is no `env` fall-through — a qualified `foo::MAP` is a real map or nothing.
fn classify_map_ns<'a>(maps: &'a MapData, map_full: &str, key: &str) -> MapClass<'a> {
    // Folded, so `@{Afkd::REPOS:k}` reaches `map afkd::repos` — and answered with the
    // declared literal, so the cycle key and a `MissingKey` fault name the map as
    // declared rather than as written.
    let Some((declared, map)) = maps.resolve(map_full) else {
        return MapClass::NotAMap;
    };
    if let Some((atoms, site)) = map.entries.get(key) {
        return MapClass::Value {
            cycle_key: format!("{declared}:{key}"),
            atoms,
            site,
        };
    }
    let candidates: Vec<&str> = map.keys.iter().map(String::as_str).collect();
    MapClass::MissingKey {
        map: declared.to_string(),
        key: key.to_string(),
        suggestion: suggest::nearest(key, &candidates),
    }
}

/// The classification of a reference name's leading `ns::` segment (ADR-0072 §1).
/// Computed **before** any single-colon dispatch (`env:`/`run:`/`MAP:`), so a `::`
/// pair always wins over a lone `:` and the reserved forms stay reserved.
enum NsForm<'a> {
    /// No leading `::` — run the existing single-colon dispatch verbatim.
    Plain,
    /// `ns::NAME` — a qualified const reference.
    Const { ns: &'a str, bare: &'a str },
    /// `ns::MAP:key` — a qualified map reference (§9).
    Map {
        ns: &'a str,
        map: &'a str,
        key: &'a str,
    },
    /// A leading `::` that is not a valid qualified form (empty/non-ident segment,
    /// `a::b::c`, `ns::`). Left literal, never a new fault (§2).
    Malformed,
}

/// Whether `s` is exactly today's const identifier `[A-Za-z_][A-Za-z0-9_]*`.
fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `s` is a namespace path — `IDENT ("::" IDENT)*`, every `::`-separated
/// segment an [`is_ident`].
///
/// Deliberately **stricter** than the definition side, which checks segments for
/// non-emptiness only (`cursor::split_namespace`): a reference whose segments are
/// not identifiers must stay a **literal atom** rather than become a
/// namespace-qualified reference. Loosening this to non-empty-only would promote
/// `a:::b` (ns `a:`) and `a::b:c::d` (ns `a::b:c`) out of [`NsForm::Malformed`],
/// where they would then miss `const_namespaces` and surface as an
/// `UnknownNamespace` fault instead of surviving literal. `is_ident` rejects the
/// empty string, so every empty segment is rejected for free.
fn is_ns_path(s: &str) -> bool {
    s.split("::").all(is_ident)
}

/// Classify `name`'s namespace path (ADR-0073 §1). The `::`-before-`:` rule made
/// concrete: the **first** `:` decides — a lone `:` is [`NsForm::Plain`] (env/run/map
/// keep their existing path), a doubled `::` splits the namespace off first, then the
/// surviving single `:` splits map from key (§9). Nesting is uncapped, so the
/// namespace is everything before the **last** `::`. A `:` is ASCII, so byte indexing
/// stays UTF-8-safe.
fn classify_ns(name: &str) -> NsForm<'_> {
    let Some(i) = name.find(':') else {
        return NsForm::Plain;
    };
    if name.as_bytes().get(i + 1) != Some(&b':') {
        return NsForm::Plain; // a lone first `:` — reserved/map, untouched.
    }
    // The first `:` gated the form; the *last* `::` cuts the namespace path off, so
    // `a::b::MAP:key` keeps `a::b` as the namespace and `MAP:key` as the rest. The
    // gate above found a `::` at `i`, so the fallback is never taken.
    let j = name.rfind("::").unwrap_or(i);
    let ns = &name[..j];
    let rest = &name[j + 2..];
    if !is_ns_path(ns) {
        return NsForm::Malformed; // an empty or non-ident segment (`::x`, `a:::b`).
    }
    match rest.split_once(':') {
        Some((map, key)) if is_ident(map) => NsForm::Map { ns, map, key },
        Some(_) => NsForm::Malformed,
        None if is_ident(rest) => NsForm::Const { ns, bare: rest },
        None => NsForm::Malformed,
    }
}

/// The lookup seam the substitution primitives call to resolve a referenced
/// name — a plain map read in phase 3, an on-demand DFS in phase 2.
trait Resolver {
    /// Resolve `name` to its `@`-free atoms, in `site`'s context: `site.scope` is the
    /// namespace an unqualified `name` resolves local-first in (ADR-0072 §3, read by
    /// both resolvers), and `site.order` the reference's merged order when it is on
    /// the usage surface (`Some`) or `None` for a definition-side reference — the
    /// phase-3 resolver uses it to raise [`Lookup::BeforeDeclared`], the phase-2
    /// resolver ignores it. `names`/`errors` let the on-demand phase-2 resolver record
    /// a [`ConfigError::ConstCycle`] as it recurses; the phase-3 map resolver ignores
    /// them.
    fn lookup(
        &mut self,
        name: &str,
        site: &Site,
        names: &[&str],
        errors: &mut Vec<Finding>,
    ) -> Lookup;
}

/// Phase-3 resolver: a read over the fully-resolved map, with cyclic names
/// reported back as [`Lookup::Cycle`] so their references stay literal (the cycle
/// was already reported in phase 2).
struct MapResolver<'a> {
    resolved: &'a HashMap<String, Vec<String>>,
    cyclic: &'a HashSet<String>,
    env: &'a dyn EnvLookup,
    /// The `@{MAP:key}` namespace (ADR-0061 §5), snapshotted from `raw.maps` before
    /// the mutable tree walk.
    maps: &'a MapData,
    /// Each const's declaration point in merged order, for the declare-before-use
    /// check on a body reference (ADR-0051).
    decl_order: &'a HashMap<String, usize>,
    /// The namespaces some `const` declares, for the `@ns::NAME` unknown-namespace
    /// check (ADR-0072 §8). A [`Canon`], so a differently-cased `@Afkd::NAME` finds the
    /// node and a hint is offered in the declared spelling.
    const_namespaces: &'a Canon,
    /// The namespaces some `map` declares, for the `@{ns::MAP:key}` unknown-namespace
    /// check (ADR-0072 §8, §9). A [`Canon`] for the same reason.
    map_namespaces: &'a Canon,
    /// Every **declared** const name (phase 1's canon, cyclic ones included), the
    /// oracle [`local_first`] asks which `scope::NAME` exists and how it is spelled. Not
    /// `resolved`, whose cyclic names are absent — a cyclic local must still capture.
    declared: &'a Canon,
    /// The `@{MAP:key}` references currently being resolved — a cycle bound. A
    /// pathological self/mutual map value (`map m { a "@{m:a}" }`, out of scope §14)
    /// leaves the ref literal via [`Lookup::Cycle`] rather than recursing forever.
    resolving: HashSet<String>,
}

impl Resolver for MapResolver<'_> {
    fn lookup(
        &mut self,
        name: &str,
        site: &Site,
        names: &[&str],
        errors: &mut Vec<Finding>,
    ) -> Lookup {
        // A qualified `@ns::…` reference (ADR-0072 §1) is classified **before** any
        // single-colon dispatch, so `::` always wins over a lone `:` and the reserved
        // `env:`/`run:`/`MAP:` forms stay reserved.
        match classify_ns(name) {
            NsForm::Const { ns, bare } => {
                if let Some(bad) = unknown_prefix(ns, self.const_namespaces) {
                    return Lookup::UnknownNamespace {
                        kind: "const",
                        namespace: bad.to_string(),
                        name: bare.to_string(),
                        suggestion: sibling_hint(bad, self.const_namespaces),
                    };
                }
                // Known namespace: resolve the full literal `name` through the const
                // tail — never as a map/env/run — since `defs` keys by full literal.
                // No local-first step: a qualified reference names exactly one const
                // and never falls back (§3). Canonicalized first, so a differently-cased
                // `@Afkd::PROMPTS` keys on the declared `afkd::PROMPTS`; an unknown name
                // falls through as written and is `Undefined` exactly as before.
                let key = canonical(self.declared, name);
                return self.resolve_const(&key, site.order);
            }
            NsForm::Map { ns, map, key } => {
                if let Some(bad) = unknown_prefix(ns, self.map_namespaces) {
                    return Lookup::UnknownNamespace {
                        kind: "map",
                        namespace: bad.to_string(),
                        name: map.to_string(),
                        suggestion: sibling_hint(bad, self.map_namespaces),
                    };
                }
                // Maps are keyed by their full literal `ns::MAP` (matching `collect_maps`);
                // `resolve_map` folds the written spelling onto that literal.
                let map_full = format!("{ns}::{map}");
                return self.resolve_map(&map_full, key, names, errors);
            }
            NsForm::Malformed => return Lookup::Undefined, // literal survival (§2).
            NsForm::Plain => {}
        }
        // The map namespace is checked **before** env so a `map env` entry shadows a
        // real environment variable of the same name (ADR-0061 §5, map first).
        match classify_map(self.maps, name, &site.scope) {
            MapClass::Value {
                cycle_key,
                atoms,
                site: entry,
            } => {
                let atoms = atoms.to_vec();
                let entry = clone_def_site(entry);
                return self.resolve_map_value(&cycle_key, &atoms, entry, names, errors);
            }
            MapClass::MissingKey {
                map,
                key,
                suggestion,
            } => {
                return Lookup::UndefinedMapKey {
                    map,
                    key,
                    suggestion,
                };
            }
            MapClass::NotAMap => {}
        }
        if let Some(found) = env_lookup(name, self.env) {
            return found;
        }
        // `@{run:…}` is reserved (ADR-0064): left literal here, resolved by the vendor
        // at run end. Checked after the map namespace so a `map run` still shadows it.
        if let Some(reserved) = run_lookup(name) {
            return reserved;
        }
        // An unqualified const resolves local-first (§3). Scope selection happens
        // **before** the declare-before-use check, so declaration order can never
        // silently change *which* const a name means: the chosen const is the one
        // ADR-0051 then judges.
        let key = local_first(name, &site.scope, |k| {
            self.declared.get(&fold_name(k)).cloned()
        });
        self.resolve_const(&key, site.order)
    }
}

impl MapResolver<'_> {
    /// The const-resolution tail shared by the plain path and a qualified `ns::NAME`:
    /// a cyclic name stays literal, a body forward-reference is `BeforeDeclared`
    /// (ADR-0051), else the resolved atoms or `Undefined`. `name` is the full literal
    /// key (`ns::NAME` for a qualified reference, matching `defs`/`resolved`).
    fn resolve_const(&self, name: &str, ref_order: Option<usize>) -> Lookup {
        if self.cyclic.contains(name) {
            return Lookup::Cycle;
        }
        // Declare-before-use (ADR-0051): a body reference (a `Some`-order site) to a
        // const declared later in merged order is a forward reference. A cyclic const
        // is caught above (it is already reported), so this only fires on a name that
        // otherwise resolves — never masking a `ConstCycle`.
        if let (Some(r), Some(&decl)) = (ref_order, self.decl_order.get(name)) {
            if decl > r {
                return Lookup::BeforeDeclared {
                    name: name.to_string(),
                };
            }
        }
        match self.resolved.get(name) {
            Some(atoms) => Lookup::Found(atoms.clone()),
            None => Lookup::Undefined,
        }
    }

    /// Classify and resolve a qualified `@{ns::MAP:key}` reference (§9), guarding a
    /// pathological map-value cycle exactly as the plain path does; a known namespace
    /// but absent map/key faults symmetrically with the plain form.
    fn resolve_map(
        &mut self,
        map_full: &str,
        key: &str,
        names: &[&str],
        errors: &mut Vec<Finding>,
    ) -> Lookup {
        match classify_map_ns(self.maps, map_full, key) {
            MapClass::Value {
                cycle_key,
                atoms,
                site,
            } => {
                let atoms = atoms.to_vec();
                let site = clone_def_site(site);
                self.resolve_map_value(&cycle_key, &atoms, site, names, errors)
            }
            MapClass::MissingKey {
                map,
                key,
                suggestion,
            } => Lookup::UndefinedMapKey {
                map,
                key,
                suggestion,
            },
            MapClass::NotAMap => Lookup::Undefined, // known ns, no such map: literal.
        }
    }

    /// Resolve a map entry's own value atoms once, guarded against a self/mutual map
    /// cycle by `cycle_key` (§7: an entry's `@{env:…}`/`@{CONST}` resolves here). The
    /// caller owns `atoms`/`site` so the `MapData` borrow has already dropped.
    fn resolve_map_value(
        &mut self,
        cycle_key: &str,
        atoms: &[String],
        site: Site,
        names: &[&str],
        errors: &mut Vec<Finding>,
    ) -> Lookup {
        if !self.resolving.insert(cycle_key.to_string()) {
            return Lookup::Cycle; // already resolving `cycle_key` — a map value cycle.
        }
        let resolved = splice_atoms(atoms, self, names, &site, errors);
        self.resolving.remove(cycle_key);
        Lookup::Found(resolved)
    }
}

/// Clone a map-entry site as a **definition-side** reference (order-free): its own
/// `@{CONST}` stays order-free (§5, the value resolves once here). The scope rides
/// along unchanged — a `map foo::M`'s entry value resolves in `foo`, whoever reads it
/// (ADR-0072 §3).
fn clone_def_site(site: &Site) -> Site {
    Site {
        file: site.file.clone(),
        line: site.line,
        scope: site.scope.clone(),
        order: None,
    }
}

/// Phase-2 resolver: resolves a const on demand, recursing into the consts it
/// references and detecting cycles with the active resolution [`Self::stack`].
struct DefResolver<'a> {
    defs: &'a HashMap<String, ConstDef>,
    resolved: HashMap<String, Vec<String>>,
    /// The names currently being resolved, deepest last — the DFS path. A name
    /// re-encountered on it closes a cycle.
    stack: Vec<String>,
    /// Names found to be part of a cycle (reported once, then left literal).
    cyclic: HashSet<String>,
    /// The namespaces some `const` declares, for the `@ns::NAME` unknown-namespace
    /// check inside a const value (ADR-0072 §8). A [`Canon`], so a differently-cased
    /// namespace resolves and its hint is the declared spelling.
    const_namespaces: &'a Canon,
    /// The fold index over `defs`' keys — the oracle [`local_first`] asks, and what
    /// canonicalizes a qualified reference onto the declared literal `defs` is keyed on.
    canon: &'a Canon,
    env: &'a dyn EnvLookup,
}

impl DefResolver<'_> {
    /// Ensure the const that `name` names **from `scope`** is resolved, returning its
    /// lookup outcome: dispatch the reserved leaves, apply ADR-0072 §3's local-first
    /// rule to an unqualified name, then resolve the full key it chose through
    /// [`Self::ensure_def`].
    fn ensure(
        &mut self,
        name: &str,
        scope: &str,
        names: &[&str],
        errors: &mut Vec<Finding>,
    ) -> Lookup {
        // A qualified `@ns::…` reference is classified first (ADR-0072 §1). A known
        // const namespace resolves through the DFS below keyed by the full literal
        // `name` (so a cross-namespace cycle is detected like any other) — but **not**
        // as an env/run leaf, since `::` wins over `env:`/`run:` (§1: `@ns::NAME` where
        // `ns` is `env` is the const `env::NAME`, never a variable). An unknown const
        // namespace faults; a map / malformed form is out of scope in a const value and
        // stays `Undefined` (a `@{M:k}` in a const value is `UndefinedConst` today,
        // matched here).
        let is_plain = match classify_ns(name) {
            NsForm::Const { ns, bare } => {
                if let Some(bad) = unknown_prefix(ns, self.const_namespaces) {
                    return Lookup::UnknownNamespace {
                        kind: "const",
                        namespace: bad.to_string(),
                        name: bare.to_string(),
                        suggestion: sibling_hint(bad, self.const_namespaces),
                    };
                }
                false // qualified const: skip the env/run leaf checks
            }
            NsForm::Map { .. } | NsForm::Malformed => return Lookup::Undefined,
            NsForm::Plain => true,
        };
        if is_plain {
            // An env reference is a leaf: it names no const, so it can neither be
            // memoized under a const name nor take part in a cycle. Answer it first.
            if let Some(found) = env_lookup(name, self.env) {
                return found;
            }
            // A `@{run:…}` reference is likewise a leaf, reserved and left literal
            // (ADR-0064) — a `const c "@{run:x}"` value survives verbatim.
            if let Some(reserved) = run_lookup(name) {
                return reserved;
            }
        }
        // An unqualified name resolves local-first in the *defining* const's namespace
        // (§3): inside `const foo::A "@{B}"`, `B` is `foo::B` when declared, else the
        // global `B`. A qualified name is already its own key.
        let key = if is_plain {
            local_first(name, scope, |k| self.canon.get(&fold_name(k)).cloned())
        } else {
            // A qualified reference is already its own key, but it may be spelled in
            // another case than the `const` that declared it — and `defs` is keyed on the
            // declared literal, so canonicalize before the DFS.
            canonical(self.canon, name)
        };
        self.ensure_def(&key, names, errors)
    }

    /// Ensure the const keyed by `name` — always a **full literal** (`ns::NAME`, or a
    /// bare global one), never a written spelling still awaiting scope resolution — is
    /// resolved (memoized), returning its lookup outcome. A key already on the
    /// resolution stack closes a [`ConfigError::ConstCycle`] naming every member from
    /// the first occurrence onward. Keying by the resolved full name is what keeps two
    /// same-named consts in different namespaces from aliasing, while the *same* const
    /// reached by a local and a qualified spelling shares one memo entry.
    fn ensure_def(&mut self, name: &str, names: &[&str], errors: &mut Vec<Finding>) -> Lookup {
        if let Some(atoms) = self.resolved.get(name) {
            return Lookup::Found(atoms.clone());
        }
        if self.cyclic.contains(name) {
            return Lookup::Cycle;
        }
        let Some(def) = self.defs.get(name) else {
            return Lookup::Undefined;
        };
        if let Some(pos) = self.stack.iter().position(|n| n == name) {
            let members: Vec<String> = self.stack[pos..].to_vec();
            for m in &members {
                self.cyclic.insert(m.clone());
            }
            errors.push(Finding {
                file: def.file.clone(),
                error: ConfigError::ConstCycle {
                    names: members,
                    line: def.line,
                },
            });
            return Lookup::Cycle;
        }

        let atoms = def.atoms.clone();
        let site = Site {
            file: def.file.clone(),
            line: def.line,
            // A const's own value resolves in the const's own namespace (§3),
            // whatever scope the reference that reached it was written in.
            scope: def.namespace.clone(),
            // A const value is a definition-side reference: a const may reference a
            // later const (order-free), which is what keeps mutual-cycle detection
            // intact (ADR-0051).
            order: None,
        };
        self.stack.push(name.to_string());
        let resolved_atoms = splice_atoms(&atoms, self, names, &site, errors);
        self.stack.pop();

        // A cycle discovered while resolving this const's references marks it
        // cyclic; do not memoize the partial (still-`@`-bearing) result.
        if self.cyclic.contains(name) {
            return Lookup::Cycle;
        }
        self.resolved
            .insert(name.to_string(), resolved_atoms.clone());
        Lookup::Found(resolved_atoms)
    }
}

impl Resolver for DefResolver<'_> {
    /// Reads only `site.scope`, never `site.order`: a const value is a definition-side
    /// reference, so const→const stays order-free (never [`Lookup::BeforeDeclared`])
    /// and cycle detection is untouched (ADR-0051).
    fn lookup(
        &mut self,
        name: &str,
        site: &Site,
        names: &[&str],
        errors: &mut Vec<Finding>,
    ) -> Lookup {
        self.ensure(name, &site.scope, names, errors)
    }
}

// --- substitution primitives (shared by phase 2 and phase 3) -----------------

/// Map an atom run, splicing whole-`@NAME` references (scalar = length-1 splice,
/// list = flatten) and interpolating `@{…}` inside any other atom. The shared
/// core behind a settings value, a `const` value, and a typed skills list.
fn splice_atoms(
    atoms: &[String],
    resolver: &mut dyn Resolver,
    names: &[&str],
    site: &Site,
    errors: &mut Vec<Finding>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(atoms.len());
    for atom in atoms {
        match as_ref_name(atom) {
            Some(name) => match resolver.lookup(name, site, names, errors) {
                Lookup::Found(vals) => out.extend(vals),
                Lookup::Undefined => {
                    errors.push(undefined_finding(name, names, site));
                    out.push(atom.clone()); // literal survival (best-effort)
                }
                Lookup::UndefinedEnv(var) => {
                    errors.push(undefined_env_finding(&var, site));
                    out.push(atom.clone());
                }
                Lookup::UndefinedMapKey {
                    map,
                    key,
                    suggestion,
                } => {
                    errors.push(undefined_map_key_finding(map, key, suggestion, site));
                    out.push(atom.clone());
                }
                Lookup::BeforeDeclared { name } => {
                    errors.push(before_declared_finding(&name, site));
                    out.push(atom.clone());
                }
                Lookup::UnknownNamespace {
                    kind,
                    namespace,
                    name,
                    suggestion,
                } => {
                    errors.push(unknown_namespace_finding(
                        kind, namespace, name, suggestion, site,
                    ));
                    out.push(atom.clone());
                }
                Lookup::Cycle => out.push(atom.clone()),
                // Unreachable for a whole atom (a `run:`/`env:` name carries a `:`, so
                // `as_ref_name` rejects it); left literal for exhaustiveness (ADR-0064).
                Lookup::Reserved => out.push(atom.clone()),
            },
            None => out.push(interpolate(atom, resolver, names, site, errors)),
        }
    }
    out
}

/// Substitute a settings value in place: expand it to its atoms, run
/// [`splice_atoms`], then rebuild (one atom ⇒ [`SettingsValue::Scalar`], many ⇒
/// [`SettingsValue::List`]). A splice never empties a non-empty source (every
/// const has ≥1 atom), so the empty case is unreachable.
fn subst_settings_value(
    v: &mut SettingsValue,
    resolver: &mut dyn Resolver,
    names: &[&str],
    site: &Site,
    errors: &mut Vec<Finding>,
) {
    let atoms = match std::mem::replace(v, SettingsValue::List(Vec::new())) {
        SettingsValue::Scalar(s) => vec![s],
        SettingsValue::List(items) => items,
    };
    let spliced = splice_atoms(&atoms, resolver, names, site, errors);
    *v = match <[String; 1]>::try_from(spliced) {
        Ok([only]) => SettingsValue::Scalar(only),
        Err(rest) => SettingsValue::List(rest),
    };
}

/// Substitute a single-string slot in place (ADR-0051 edge 2): a whole-`@NAME`
/// value **must** resolve to a scalar ([`ConfigError::ConstNotScalar`] otherwise),
/// and any other string is `@{…}`-interpolated.
fn subst_scalar(
    s: &mut String,
    resolver: &mut dyn Resolver,
    names: &[&str],
    site: &Site,
    errors: &mut Vec<Finding>,
) {
    if let Some(name) = as_ref_name(s) {
        match resolver.lookup(name, site, names, errors) {
            Lookup::Found(vals) if vals.len() == 1 => {
                if let Some(only) = vals.into_iter().next() {
                    *s = only;
                }
            }
            Lookup::Found(_) => errors.push(not_scalar_finding(name, site)),
            Lookup::Undefined => errors.push(undefined_finding(name, names, site)),
            Lookup::UndefinedEnv(var) => errors.push(undefined_env_finding(&var, site)),
            Lookup::UndefinedMapKey {
                map,
                key,
                suggestion,
            } => errors.push(undefined_map_key_finding(map, key, suggestion, site)),
            Lookup::UnknownNamespace {
                kind,
                namespace,
                name,
                suggestion,
            } => errors.push(unknown_namespace_finding(
                kind, namespace, name, suggestion, site,
            )),
            Lookup::BeforeDeclared { name } => errors.push(before_declared_finding(&name, site)),
            Lookup::Cycle => {}
            // Unreachable for a whole atom (a `run:`/`env:` name carries a `:`); left
            // literal for exhaustiveness — `*s` keeps its verbatim text (ADR-0064).
            Lookup::Reserved => {}
        }
        return;
    }
    let new = interpolate(s, resolver, names, site, errors);
    if new != *s {
        *s = new;
    }
}

/// Interpolate `@{NAME}` occurrences inside a string (ADR-0051): `@@{` yields a
/// literal `@{`; `@{NAME}` resolves to the scalar text of `NAME` (a list is a
/// [`ConfigError::ConstNotScalar`], an absent name a [`ConfigError::UndefinedConst`],
/// each left literal); an unterminated `@{` (no `}` before end) stays literal.
fn interpolate(
    s: &str,
    resolver: &mut dyn Resolver,
    names: &[&str],
    site: &Site,
    errors: &mut Vec<Finding>,
) -> String {
    // The overwhelmingly common no-`@` case scans and allocates nothing extra.
    if !s.contains('@') {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        // `@@{` → a literal `@{` (the escape hatch for a genuine `@{`).
        if chars[i] == '@' && chars.get(i + 1) == Some(&'@') && chars.get(i + 2) == Some(&'{') {
            out.push_str("@{");
            i += 3;
            continue;
        }
        // `@{…}` → interpolate up to the first `}`; an unterminated `@{` is literal.
        if chars[i] == '@' && chars.get(i + 1) == Some(&'{') {
            match chars[i + 2..].iter().position(|&c| c == '}') {
                Some(rel) => {
                    let name: String = chars[i + 2..i + 2 + rel].iter().collect();
                    match resolver.lookup(&name, site, names, errors) {
                        Lookup::Found(vals) if vals.len() == 1 => {
                            out.push_str(&vals[0]);
                        }
                        Lookup::Found(_) => {
                            errors.push(not_scalar_finding(&name, site));
                            push_literal_ref(&mut out, &name);
                        }
                        Lookup::Undefined => {
                            errors.push(undefined_finding(&name, names, site));
                            push_literal_ref(&mut out, &name);
                        }
                        Lookup::UndefinedEnv(var) => {
                            errors.push(undefined_env_finding(&var, site));
                            push_literal_ref(&mut out, &name);
                        }
                        Lookup::UndefinedMapKey {
                            map,
                            key,
                            suggestion,
                        } => {
                            errors.push(undefined_map_key_finding(map, key, suggestion, site));
                            push_literal_ref(&mut out, &name);
                        }
                        Lookup::UnknownNamespace {
                            kind,
                            namespace,
                            name: bare,
                            suggestion,
                        } => {
                            errors.push(unknown_namespace_finding(
                                kind, namespace, bare, suggestion, site,
                            ));
                            push_literal_ref(&mut out, &name);
                        }
                        Lookup::BeforeDeclared { name: bound } => {
                            errors.push(before_declared_finding(&bound, site));
                            push_literal_ref(&mut out, &name);
                        }
                        Lookup::Cycle => push_literal_ref(&mut out, &name),
                        // The real `@{run:KEY}` path (ADR-0064): reserved, left
                        // literal and **not** faulted here, so it survives the const pass
                        // for its run-time surface to resolve — the vendor's comment
                        // substitution at run end, or the late-bind of a context key
                        // (`@{run:scratch_dir}`) at spawn. Illegal keys are the load-time
                        // gate's to fault ([`crate::validate`]), not this pass's.
                        Lookup::Reserved => push_literal_ref(&mut out, &name),
                    }
                    i += 2 + rel + 1; // past the closing `}`
                }
                None => {
                    out.push_str("@{");
                    i += 2;
                }
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Copy an unresolved `@{NAME}` back verbatim (a best-effort literal survival).
fn push_literal_ref(out: &mut String, name: &str) {
    out.push_str("@{");
    out.push_str(name);
    out.push('}');
}

/// Whether `atom` is a whole-atom reference — exactly `@` followed by the grammar
/// `IDENT ("::" IDENT)*` (ADR-0073 §1) — returning the bare (possibly qualified)
/// name. Nesting is uncapped, so `@a::b::c` is a reference; a glued atom
/// (`@NAME/x`, `git@github.com`, `path/@N`, `@@{U}`) is still a literal word, and so
/// is a malformed qualified atom (`@foo::`, `@::X`, `@a::b::`) — whole-atom-only,
/// every segment an identifier ([`is_ns_path`], the same predicate `classify_ns`
/// uses, so the two reference surfaces cannot drift).
fn as_ref_name(atom: &str) -> Option<&str> {
    let rest = atom.strip_prefix('@')?;
    is_ns_path(rest).then_some(rest)
}

/// A finding for a reference to an undefined const, with a did-you-mean candidate.
fn undefined_finding(name: &str, names: &[&str], site: &Site) -> Finding {
    Finding {
        file: site.file.clone(),
        error: ConfigError::UndefinedConst {
            name: name.to_string(),
            line: site.line,
            suggestion: suggest::nearest(name, names),
        },
    }
}

/// A finding for a body reference to a `const` declared later in merged order — the
/// declare-before-use fault (ADR-0051), located at the reference.
fn before_declared_finding(name: &str, site: &Site) -> Finding {
    Finding {
        file: site.file.clone(),
        error: ConfigError::ConstReferencedBeforeDeclared {
            name: name.to_string(),
            line: site.line,
        },
    }
}

/// A finding for an `@{env:NAME}` whose variable is unset or empty. No
/// did-you-mean: the candidate set would be the process environment, which is not
/// ours to enumerate into a diagnostic.
fn undefined_env_finding(var: &str, site: &Site) -> Finding {
    Finding {
        file: site.file.clone(),
        error: ConfigError::UndefinedEnv {
            name: var.to_string(),
            line: site.line,
        },
    }
}

/// A finding for a `@{MAP:key}` whose map lacks the key (ADR-0061 §5), located at
/// the reference and carrying a did-you-mean against that map's keys.
fn undefined_map_key_finding(
    map: String,
    key: String,
    suggestion: Option<String>,
    site: &Site,
) -> Finding {
    Finding {
        file: site.file.clone(),
        error: ConfigError::UndefinedMapKey {
            map,
            key,
            line: site.line,
            suggestion,
        },
    }
}

/// A finding for a qualified `@ns::…` reference whose namespace no definition of the
/// resolved kind declares (ADR-0072 §8), located at the reference. `namespace` is the
/// first unresolvable prefix and `suggestion` its nearest sibling (ADR-0073 §3),
/// both computed by the resolver that holds the registry.
fn unknown_namespace_finding(
    kind: &'static str,
    namespace: String,
    name: String,
    suggestion: Option<String>,
    site: &Site,
) -> Finding {
    Finding {
        file: site.file.clone(),
        error: ConfigError::UnknownNamespace {
            kind,
            name,
            namespace,
            line: site.line,
            suggestion,
        },
    }
}

/// The prefix of `ns` to blame for an unknown namespace (ADR-0073 §3), judged
/// against a **prefix-closed** per-kind registry so membership is the node oracle.
fn unknown_prefix<'a>(ns: &'a str, namespaces: &Canon) -> Option<&'a str> {
    namespace::first_unknown_prefix(ns, |prefix| namespaces.contains_key(&fold_name(prefix)))
}

/// The hint for a blamed namespace prefix, over the `kind` registry — the nearest
/// **sibling** namespace, so it names a namespace alone and never a whole `ns::name`
/// (ADR-0072 §8, ADR-0073 §3/§4).
fn sibling_hint(blamed: &str, namespaces: &Canon) -> Option<String> {
    // The `values` are the declared literals, so the hint offers the spelling the
    // operator can paste — never a folded key.
    namespace::nearest_sibling(blamed, namespaces.values().map(String::as_str))
}

/// Index every name in `declared` by its fold, first declaration winning per folded
/// key — the [`Canon`] constructor for a registry whose members are namespace rungs
/// rather than whole definitions.
fn fold_index<'a>(declared: impl Iterator<Item = &'a str>) -> Canon {
    let mut canon = Canon::new();
    for name in declared {
        canon
            .entry(fold_name(name))
            .or_insert_with(|| name.to_string());
    }
    canon
}

/// The declared literal `written` names in `canon`, or `written` itself when no
/// declaration folds equal — the one canonicalization step a **qualified** reference
/// takes before it becomes a registry key. The fall-through preserves today's
/// `Undefined` / `NotAMap` outcomes for a name that simply does not exist.
fn canonical(canon: &Canon, written: &str) -> String {
    canon
        .get(&fold_name(written))
        .cloned()
        .unwrap_or_else(|| written.to_string())
}

/// A finding for a list const used where a single value is required.
fn not_scalar_finding(name: &str, site: &Site) -> Finding {
    Finding {
        file: site.file.clone(),
        error: ConfigError::ConstNotScalar {
            name: name.to_string(),
            line: site.line,
        },
    }
}

// --- the phase-3 tree walk ---------------------------------------------------

/// The enclosing definition's substitution context, threaded down the walk: where its
/// text lives, whose namespace its unqualified references resolve in (ADR-0072 §3),
/// and its merged order. One borrowed struct rather than three loose parameters, which
/// would push [`walk_step`] past clippy's `too_many_arguments`.
struct Ctx<'a> {
    /// The file the definition was written in.
    file: &'a Path,
    /// The definition's namespace (empty = global).
    scope: &'a str,
    /// The definition's merged order — every reference in its body is a usage-surface
    /// reference at this order, direction-checked against a const's declaration order.
    order: usize,
}

impl Ctx<'_> {
    /// The [`Site`] of a reference on `line` of this definition's body.
    fn site(&self, line: usize) -> Site {
        Site {
            file: self.file.to_path_buf(),
            line,
            scope: self.scope.to_string(),
            order: Some(self.order),
        }
    }
}

/// Walk every stringly-typed leaf of the merged tree, substituting references in
/// place. Rides the one vendor-blind layer (ADR-0006): it substitutes at the
/// generic `RawConfig`/`SettingsTree`/`Step` string level and never learns a
/// vendor key.
fn substitute_tree(
    raw: &mut RawConfig,
    resolver: &mut dyn Resolver,
    names: &[&str],
    errors: &mut Vec<Finding>,
) {
    for svc in &mut raw.services {
        let file = svc.file.clone();
        let scope = svc.namespace.clone();
        let def_line = svc.line;
        let ctx = Ctx {
            file: &file,
            scope: &scope,
            order: svc.order,
        };
        // The `work_dir`/`root` path (a single-value slot).
        let root_site = ctx.site(svc.work_dir_line.unwrap_or(def_line));
        subst_path(&mut svc.root, resolver, names, &root_site, errors);
        // The trigger's opaque settings tree.
        if let Some(trigger) = &mut svc.trigger {
            walk_settings(&mut trigger.settings, resolver, names, &ctx, errors);
        }
        // The service-level env bindings (each a single-value slot).
        for b in &mut svc.env {
            subst_scalar(&mut b.value, resolver, names, &ctx.site(b.line), errors);
        }
        // The whole-service `sandbox NAME` reference (a definition name; included
        // for uniformity — a bare name never starts with `@`, so it is a no-op).
        if let Some(name) = &mut svc.sandbox {
            subst_scalar(name, resolver, names, &ctx.site(def_line), errors);
        }
        // The whole-service `queue NAME` reference, the twin of the `sandbox` arm
        // above — sited at the `queue` key's own line, which the key records (the
        // `sandbox` key does not, so it falls back to the service header).
        if let Some(name) = &mut svc.queue {
            let site = ctx.site(svc.queue_line.unwrap_or(def_line));
            subst_scalar(name, resolver, names, &site, errors);
        }
        // The `icon STRING` is an interpolable scalar, so an `icon "@{PREFIX}"`
        // resolves its `@CONST` like any other value.
        if let Some(i) = &mut svc.icon {
            subst_scalar(i, resolver, names, &ctx.site(def_line), errors);
        }
        // The `description STRING` is an interpolable scalar too, sited at the service
        // header like the icon (the key records no line of its own).
        if let Some(d) = &mut svc.description {
            subst_scalar(d, resolver, names, &ctx.site(def_line), errors);
        }
        walk_steps(&mut svc.init, resolver, names, &ctx, def_line, errors);
        walk_steps(&mut svc.on_trigger, resolver, names, &ctx, def_line, errors);
        walk_steps(&mut svc.cleanup, resolver, names, &ctx, def_line, errors);
    }
    for wf in &mut raw.workflows {
        let file = wf.file.clone();
        let scope = wf.item.namespace.clone();
        let def_line = wf.item.line;
        let ctx = Ctx {
            file: &file,
            scope: &scope,
            order: wf.order,
        };
        walk_steps(&mut wf.item.steps, resolver, names, &ctx, def_line, errors);
    }
    for ag in &mut raw.agents {
        let file = ag.file.clone();
        let scope = ag.item.namespace.clone();
        let def_line = ag.item.line;
        let ctx = Ctx {
            file: &file,
            scope: &scope,
            order: ag.order,
        };
        walk_settings(&mut ag.item.settings, resolver, names, &ctx, errors);
        // The promoted typed `skills` list is a value string-list (B1): splice it
        // exactly as a settings list, so `skills @CODE_SKILLS` de-duplicates like
        // `read_only @TRUST_BASE` rather than surviving literal to the engine.
        ag.item.skills = splice_atoms(
            &ag.item.skills,
            resolver,
            names,
            &ctx.site(def_line),
            errors,
        );
    }
    for sb in &mut raw.sandboxes {
        let file = sb.file.clone();
        let scope = sb.namespace.clone();
        let ctx = Ctx {
            file: &file,
            scope: &scope,
            order: sb.order,
        };
        walk_settings(&mut sb.policy, resolver, names, &ctx, errors);
    }
    // A `plugin NAME { … }` body is a generic settings tree (ADR-0082 §1), so it is
    // substituted exactly like a sandbox policy — `port @{WEBUI_PORT}` and
    // `token @{env:TOKEN}` resolve as they do everywhere else. The block's **name** is
    // deliberately *not* walked: a definition's own name is never a const reference, and
    // leaving it out is what lets a companion be named `@scope/leaf` without the leading
    // `@` raising an `UndefinedConst`.
    for pb in &mut raw.plugins {
        let file = pb.file.clone();
        let scope = pb.namespace.clone();
        let ctx = Ctx {
            file: &file,
            scope: &scope,
            order: pb.order,
        };
        walk_settings(&mut pb.settings, resolver, names, &ctx, errors);
    }
    // The process-global `runs_dir` path (a single-value slot), substituted like a
    // service `work_dir` so `@{HOME}/runs` resolves before validate collapses it.
    for rd in &mut raw.runs_dirs {
        let site = Site {
            file: rd.file.clone(),
            line: rd.item.line,
            // A `runs_dir`/`bind`/`top` is process-global: it carries no namespace, so
            // its references resolve in global scope.
            scope: String::new(),
            order: Some(rd.order),
        };
        subst_scalar(&mut rd.item.value, resolver, names, &site, errors);
    }
    // The host `bind`/client `top` blocks are generic settings trees (ADR-0060), so
    // substitute their bodies exactly like a sandbox policy — the ADR's
    // `password @{env:AFKD_TOP_PASSWORD}` and any `@const` resolve uniformly.
    for b in &mut raw.binds {
        let file = b.file.clone();
        let ctx = Ctx {
            file: &file,
            scope: "",
            order: b.order,
        };
        walk_settings(&mut b.item.settings, resolver, names, &ctx, errors);
    }
    for t in &mut raw.tops {
        let file = t.file.clone();
        let ctx = Ctx {
            file: &file,
            scope: "",
            order: t.order,
        };
        walk_settings(&mut t.item.settings, resolver, names, &ctx, errors);
    }
}

/// Recurse a settings tree, substituting every entry's value and descending into
/// its nested block.
fn walk_settings(
    tree: &mut SettingsTree,
    resolver: &mut dyn Resolver,
    names: &[&str],
    ctx: &Ctx<'_>,
    errors: &mut Vec<Finding>,
) {
    for entry in tree.entries_mut() {
        if let Some(value) = &mut entry.value {
            subst_settings_value(value, resolver, names, &ctx.site(entry.line), errors);
        }
        if let Some(block) = &mut entry.block {
            walk_settings(block, resolver, names, ctx, errors);
        }
    }
}

/// Recurse a step body, substituting the string operands of every leaf step.
fn walk_steps(
    steps: &mut [Step],
    resolver: &mut dyn Resolver,
    names: &[&str],
    ctx: &Ctx<'_>,
    def_line: usize,
    errors: &mut Vec<Finding>,
) {
    for step in steps {
        walk_step(step, resolver, names, ctx, def_line, errors);
    }
}

/// Substitute the string operands of every command leaf in a guard expression, so
/// `@CONST` still reaches a guard's operands through `&&`/`||`/`not` (ADR-0053 §2).
fn walk_guard(
    guard: &mut Guard,
    resolver: &mut dyn Resolver,
    names: &[&str],
    ctx: &Ctx<'_>,
    def_line: usize,
    errors: &mut Vec<Finding>,
) {
    match guard {
        Guard::Cmd(step) => walk_step(step, resolver, names, ctx, def_line, errors),
        Guard::Not(inner) => walk_guard(inner, resolver, names, ctx, def_line, errors),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
            walk_guard(lhs, resolver, names, ctx, def_line, errors);
            walk_guard(rhs, resolver, names, ctx, def_line, errors);
        }
    }
}

/// Substitute one step's string operands, recursing into body-bearing variants.
///
/// The `match` has **no wildcard** on purpose: a step variant added later cannot
/// be silently skipped by the pass — the compiler forces a decision for it here.
fn walk_step(
    step: &mut Step,
    resolver: &mut dyn Resolver,
    names: &[&str],
    ctx: &Ctx<'_>,
    def_line: usize,
    errors: &mut Vec<Finding>,
) {
    // The line most leaf steps carry none of their own, so their references
    // locate to the enclosing construct's header.
    let at = |line: usize| ctx.site(line);
    match step {
        Step::RunAgent { name, over } => {
            // A definition-name reference, like `run_workflow`/`in_sandbox` below: a
            // bare name never starts with `@`, so this is a no-op for one, and
            // `validate` — which runs after `resolve` — name-checks the result.
            subst_scalar(name, resolver, names, &at(def_line), errors);
            match &mut over.prompt {
                Prompt::Inline(s) | Prompt::File(s) => {
                    subst_scalar(s, resolver, names, &at(def_line), errors)
                }
                Prompt::Empty => {}
            }
            // The call-site `skills` override is a typed value string-list (B1):
            // splice it like the definition's list.
            if let Some(list) = &mut over.skills {
                *list = splice_atoms(list, resolver, names, &at(def_line), errors);
            }
            walk_settings(&mut over.worker, resolver, names, ctx, errors);
        }
        Step::RunWorkflow { name } => subst_scalar(name, resolver, names, &at(def_line), errors),
        Step::RunCmd {
            cmd,
            timeout: _,
            detached: _,
        } => subst_scalar(cmd, resolver, names, &at(def_line), errors),
        Step::PathExists { path } => subst_scalar(path, resolver, names, &at(def_line), errors),
        Step::IsFile { path } => subst_scalar(path, resolver, names, &at(def_line), errors),
        Step::IsDir { path } => subst_scalar(path, resolver, names, &at(def_line), errors),
        Step::DeleteFile { path, props } => {
            subst_scalar(path, resolver, names, &at(def_line), errors);
            walk_settings(props, resolver, names, ctx, errors);
        }
        Step::DeleteDir { path, props } => {
            subst_scalar(path, resolver, names, &at(def_line), errors);
            walk_settings(props, resolver, names, ctx, errors);
        }
        Step::CreateDir { path, props } => {
            subst_scalar(path, resolver, names, &at(def_line), errors);
            walk_settings(props, resolver, names, ctx, errors);
        }
        Step::RunPlugin {
            name,
            verb,
            props,
            line,
        } => {
            // Both operands are bare-or-quoted words, so `@CONST` substitutes in
            // each exactly as `run_workflow`'s name does — a word with no `@` is a
            // no-op, and a rule that applied to one of two adjacent operands would
            // be the surprising one. The step carries its own line, so its
            // references locate to it rather than the enclosing definition.
            subst_scalar(name, resolver, names, &at(*line), errors);
            subst_scalar(verb, resolver, names, &at(*line), errors);
            walk_settings(props, resolver, names, ctx, errors);
        }
        Step::Break { .. }
        | Step::AfkdQuit { .. }
        | Step::AfkdReload { .. }
        | Step::Sleep { .. } => {}
        // v2 code is lowered from a checked program, whose constants are already
        // evaluated: it never passes through this v1 pass.
        Step::Code { .. } => {}
        Step::AfkdLifecycle { target, .. } => {
            // A `Named` operand is a definition-name reference (like `in_sandbox
            // NAME`), so `@CONST` substitutes here and `validate` — which runs after
            // `resolve` — name-checks the result. `self` is a reserved literal.
            if let LifecycleTarget::Named(name) = target {
                subst_scalar(name, resolver, names, &at(def_line), errors);
            }
        }
        Step::AfkdQueue { queue, .. } => {
            // A definition-name reference (like `in_sandbox NAME`); a bare name never
            // starts with `@`, so this is a no-op unless a const was written, included
            // for uniformity (N1). The **width** is already a `usize` by here — the
            // grammar parsed it, as it does the declaration's — so nothing substitutes
            // into it.
            subst_scalar(queue, resolver, names, &at(def_line), errors);
        }
        Step::InWorktree { rev, body } => {
            subst_scalar(rev, resolver, names, &at(def_line), errors);
            walk_steps(body, resolver, names, ctx, def_line, errors);
        }
        Step::InSandbox { name, body } => {
            // A definition-name reference (like `sandbox NAME`); a bare name never
            // starts with `@`, so this is a no-op, included for uniformity (N1).
            subst_scalar(name, resolver, names, &at(def_line), errors);
            walk_steps(body, resolver, names, ctx, def_line, errors);
        }
        Step::If {
            guard,
            body,
            else_body,
        } => {
            walk_guard(guard, resolver, names, ctx, def_line, errors);
            walk_steps(body, resolver, names, ctx, def_line, errors);
            walk_steps(else_body, resolver, names, ctx, def_line, errors);
        }
        Step::Repeat { times: _, body } => walk_steps(body, resolver, names, ctx, def_line, errors),
        Step::InParallel { body } => walk_steps(body, resolver, names, ctx, def_line, errors),
        Step::InEnv { bindings, body } => {
            for b in bindings {
                subst_scalar(&mut b.value, resolver, names, &at(b.line), errors);
            }
            walk_steps(body, resolver, names, ctx, def_line, errors);
        }
        Step::Fail {
            reason,
            line,
            file: _,
        } => {
            if let Some(r) = reason {
                subst_scalar(r, resolver, names, &at(*line), errors);
            }
        }
        // Dead post-expansion: the loop pass ([`crate::loops`]) runs before this one
        // and leaves no `Step::ForEach`. Walk the body rather than panic, so a future
        // ordering bug degrades gracefully instead of crashing this walker.
        Step::ForEach { body, .. } => walk_steps(body, resolver, names, ctx, def_line, errors),
    }
}

/// Substitute a `PathBuf` slot (a service `work_dir`/`root`) through its string
/// form, rewriting only when the substitution changed it.
fn subst_path(
    p: &mut PathBuf,
    resolver: &mut dyn Resolver,
    names: &[&str],
    site: &Site,
    errors: &mut Vec<Finding>,
) {
    let mut s = p.to_string_lossy().into_owned();
    subst_scalar(&mut s, resolver, names, site, errors);
    if Path::new(&s) != p.as_path() {
        *p = PathBuf::from(s);
    }
}

#[cfg(test)]
mod tests {
    //! End-to-end resolution tests driving the whole pass through the public load
    //! surface — [`ConfigLoader::load`] (first-`Err`) and
    //! [`ConfigLoader::load_collecting`] (gather-all) over a [`MemoryLoader`] — the
    //! same idiom as [`crate::resolve`]'s tests. Each ADR-0051 decision has a test.

    use super::{as_ref_name, classify_ns, NsForm};
    use crate::*;

    /// Load a single in-memory main file, returning the first fault on error.
    fn load(src: &str) -> Result<Config, ConfigError> {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .load()
    }

    /// Load a single in-memory main file in collecting mode.
    fn collect(src: &str) -> LoadOutcome {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .load_collecting()
    }

    /// Load a single in-memory main file against a **pinned** environment, so the
    /// test never depends on what the runner happened to export.
    fn load_env(src: &str, vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let env: std::collections::HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .env(env)
            .load()
    }

    /// The first finding matching `pred`, or a panic naming the outcome.
    fn find(o: &LoadOutcome, pred: impl Fn(&ConfigError) -> bool) -> &Finding {
        o.errors
            .iter()
            .find(|f| pred(&f.error))
            .unwrap_or_else(|| panic!("no matching finding in {:?}", o.errors))
    }

    /// The one trigger-settings scalar of the (single) loaded service.
    fn trigger_scalar(cfg: &Config, key: &str) -> String {
        cfg.services[0]
            .trigger
            .settings
            .opt_scalar(key)
            .unwrap_or_else(|| panic!("no scalar `{key}`"))
            .to_string()
    }

    // --- the `plugin NAME { … }` block (ADR-0082 §1) ---------------------------

    /// A `plugin` **body** goes through the const pass exactly as a sandbox policy does —
    /// `@CONST`, `@{NAME}` and `@{env:…}` all resolve inside it — while the block's own
    /// **name is never walked**, so an `@`-leading companion name is not a const reference
    /// and can never raise `UndefinedConst`.
    #[test]
    fn a_plugin_body_resolves_const_and_env_references_but_its_name_is_never_one() {
        let cfg = load_env(
            concat!(
                "const WEBUI_PORT 8770\n",
                "const ALLOWED 10.0.0.1 10.0.0.2\n",
                "plugin @testplugs/webui {\n",
                // Bare, the `@NAME` form — `{` is a token boundary, so the braced form
                // only ever appears inside a quoted value (as `title` does below).
                "  port @WEBUI_PORT\n",
                "  token \"@{env:WEBUI_TOKEN}\"\n",
                "  allow @ALLOWED\n",
                "  title \"媒体 on @{WEBUI_PORT}\"\n",
                "}\n",
            ),
            &[("WEBUI_TOKEN", "s3cret")],
        )
        .expect("the body resolves and the name is not a reference");
        let block = &cfg.plugins[0];
        // The name survived verbatim: no const lookup, no shearing at `@` or `/`.
        assert_eq!(block.name, "@testplugs/webui");
        assert_eq!(block.settings.opt_scalar("port"), Some("8770"));
        assert_eq!(block.settings.opt_scalar("token"), Some("s3cret"));
        // A list-valued const splices, exactly as it does in a sandbox policy.
        assert_eq!(block.settings.list("allow"), vec!["10.0.0.1", "10.0.0.2"]);
        // …and an interpolation inside a quoted value lands mid-string.
        assert_eq!(block.settings.opt_scalar("title"), Some("媒体 on 8770"));

        // The negative control: no `const` of that name is declared anywhere, and the
        // block still loads — the name is not resolved, so there is nothing to miss.
        let cfg = load("plugin @testplugs/webui { }\n").expect("an unresolvable-looking name");
        assert_eq!(cfg.plugins[0].name, "@testplugs/webui");

        // …and the positive control for the *body*: an undefined reference **there** is
        // still the ordinary fault, so the test above is about the name, not about the
        // pass skipping the block.
        let err = load("plugin webui { port @NOPE }\n")
            .expect_err("an undefined const in the body still faults");
        assert!(
            matches!(&err, ConfigError::UndefinedConst { name, .. } if name == "NOPE"),
            "{err:?}"
        );
    }

    // --- @{env:NAME} environment references (ADR-0056) -------------------------

    #[test]
    fn an_env_reference_interpolates_into_a_settings_value() {
        // The motivating case: a forge token named at its use site, never written down.
        let cfg = load_env(
            "service s { trigger kanban { repo \"a/b\"; token \"@{env:MY_BOARD_TOKEN}\" } \
             run { run_cmd \"true\" } }",
            &[("MY_BOARD_TOKEN", "pat-abc123")],
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "token"), "pat-abc123");
    }

    #[test]
    fn different_services_can_name_different_variables() {
        // Why this is a use-site reference and not one baked-in variable name: two
        // services, two tokens, no coupling to a magic name in the vendor crate.
        let cfg = load_env(
            "service one { trigger kanban { repo \"o/1\"; token \"@{env:TOK_ONE}\" } \
               run { run_cmd \"true\" } }\n\
             service two { trigger kanban { repo \"o/2\"; token \"@{env:TOK_TWO}\" } \
               run { run_cmd \"true\" } }",
            &[("TOK_ONE", "first"), ("TOK_TWO", "second")],
        )
        .unwrap();
        let tok = |i: usize| {
            cfg.services[i]
                .trigger
                .settings
                .opt_scalar("token")
                .unwrap()
                .to_string()
        };
        assert_eq!(
            (tok(0), tok(1)),
            ("first".to_string(), "second".to_string())
        );
    }

    #[test]
    fn an_unset_variable_is_a_hard_fault_not_an_empty_string() {
        // The whole point: a missing credential fails at load, naming the variable.
        // It must never interpolate to "" and authenticate as nobody at first poll.
        let err = load_env(
            "service s { trigger kanban { repo \"a/b\"; token \"@{env:ABSENT_TOKEN}\" } \
             run { run_cmd \"true\" } }",
            &[],
        )
        .unwrap_err();
        match err {
            ConfigError::UndefinedEnv { name, .. } => assert_eq!(name, "ABSENT_TOKEN"),
            other => panic!("expected UndefinedEnv, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_variable_is_treated_as_unset() {
        // `export TOK=` is the same mistake as forgetting to export it at all.
        let err = load_env(
            "service s { trigger kanban { repo \"a/b\"; token \"@{env:EMPTY_TOKEN}\" } \
             run { run_cmd \"true\" } }",
            &[("EMPTY_TOKEN", "")],
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::UndefinedEnv { .. }), "{err:?}");
    }

    #[test]
    fn an_env_reference_composes_with_consts_and_surrounding_text() {
        // `@{env:…}` is an ordinary interpolation: it may sit inside a const, and it
        // may be glued to literal text and to other references.
        let cfg = load_env(
            "const HOST \"git.example.com\"\n\
             const URL \"https://@{env:USER}@@{HOST}\"\n\
             service s { trigger kanban { repo \"a/b\"; token \"t\"; base_url \"@{URL}\" } \
             run { run_cmd \"true\" } }",
            &[("USER", "bot")],
        )
        .unwrap();
        // `@@{` is the escape for a literal `@{`, so HOST is NOT substituted here —
        // the const's text is `https://bot@{HOST}` after the env interpolation.
        assert_eq!(trigger_scalar(&cfg, "base_url"), "https://bot@{HOST}");
    }

    #[test]
    fn an_env_reference_resolves_inside_a_const_definition() {
        let cfg = load_env(
            "const TOKEN \"@{env:MY_TOK}\"\n\
             service s { trigger kanban { repo \"a/b\"; token \"@{TOKEN}\" } \
             run { run_cmd \"true\" } }",
            &[("MY_TOK", "via-const")],
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "token"), "via-const");
    }

    #[test]
    fn a_dollar_variable_is_never_touched_by_this_pass() {
        // The regression lock behind choosing `@{env:…}` over `$VAR`. `$AFKD_SCRATCH_DIR`
        // does not exist at config-load time — it is minted per run — and `$TOK` in a
        // run_cmd belongs to the shell, which expands it AFTER run_cmd narrates the
        // command. Both must survive this pass byte-for-byte.
        let cfg = load_env(
            "service s { trigger interval { every 1h } \
             run { run_cmd \"test -f $AFKD_SCRATCH_DIR/ok && curl -H $TOK\" } }",
            &[],
        )
        .unwrap();
        let Step::RunCmd { cmd, .. } = &cfg.services[0].on_trigger[0] else {
            panic!(
                "expected a run_cmd, got {:?}",
                cfg.services[0].on_trigger[0]
            );
        };
        assert_eq!(cmd, "test -f $AFKD_SCRATCH_DIR/ok && curl -H $TOK");
    }

    #[test]
    fn an_env_reference_and_a_dollar_var_coexist_in_one_operand() {
        // A single operand may mix both mechanisms: `@{env:BASE}` resolves at load,
        // and `$AFKD_SCRATCH_DIR` survives byte-for-byte. afkd expands nothing in
        // `$` (ADR-0057 reverted) — the literal `$AFKD_SCRATCH_DIR` is left for the
        // downstream shell, so this operand's `$` half is untouched here.
        let cfg = load_env(
            "service s { trigger interval { every 1h } \
             run { is_file \"@{env:BASE}/$AFKD_SCRATCH_DIR/plan.ok\" } }",
            &[("BASE", "/base")],
        )
        .unwrap();
        let Step::IsFile { path } = &cfg.services[0].on_trigger[0] else {
            panic!(
                "expected an is_file, got {:?}",
                cfg.services[0].on_trigger[0]
            );
        };
        assert_eq!(path, "/base/$AFKD_SCRATCH_DIR/plan.ok");
    }

    #[test]
    fn a_const_reference_substitutes_into_a_service_icon() {
        // `icon` is an interpolable scalar walked by the const pass, so an `icon "@{X}"`
        // resolves its `@CONST` like any other value rather than staying literal.
        let cfg = load(
            "const STAR ⭐\n\
             service s { icon \"@{STAR}\"; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].icon, "⭐");
    }

    #[test]
    fn a_description_interpolates_a_const_and_an_env_reference() {
        // `description` is an interpolable scalar walked by the const pass, so **both**
        // reference mechanisms resolve inside one value: a `@{CONST}` and ADR-0056's
        // `@{env:NAME}`. A missing arm leaves the `@{…}` literal in the sentence, which
        // passes `description_fault` unharmed — so the assertion is on the lowered text,
        // not on the load succeeding.
        let cfg = load_env(
            "const NOTE \"mails the 每日 listing summary\"\n\
             service s { description \"@{NOTE} to @{env:TEAM}\"; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
            &[("TEAM", "ops ✓")],
        )
        .unwrap();
        assert_eq!(
            cfg.services[0].description,
            "mails the 每日 listing summary to ops ✓"
        );
    }

    #[test]
    fn a_const_reference_substitutes_into_a_service_queue() {
        // The `queue` reference is interpolable like `sandbox`/`icon`. Neither
        // substitution site is exhaustively destructured, so a missing arm compiles
        // clean and ships as a wrong load-time fault — the `load()` here is half the
        // assertion, since an un-substituted `@{LANE}` reaches `validate` literal and
        // faults `UnknownQueue`.
        let cfg = load(
            "const LANE 媒体-heavy
             queue 媒体-heavy
             service s { queue \"@{LANE}\" { priority high }; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
        )
        .unwrap();
        // The bag rides along, and the level is NOT substituted — it is parsed in the
        // grammar like `autostart`'s boolean, so only the name goes through the const
        // pass.
        assert_eq!(
            cfg.services[0].queue,
            Some(QueueRef {
                name: "媒体-heavy".into(),
                priority: QueuePriority::High,
            })
        );
    }

    #[test]
    fn an_undefined_const_in_a_queue_is_located_at_the_queue_key() {
        // The `queue` key records its own line, so a fault inside the value points at
        // the key rather than at the service header (which is all `sandbox` can do).
        let err = load(
            "queue heavy
             service s {\n  \
               trigger interval { every 1h }\n  \
               run { run_cmd \"true\" }\n  \
               queue \"@{NOPE}\"\n\
             }",
        )
        .unwrap_err();
        match err {
            ConfigError::UndefinedConst { name, line, .. } => {
                assert_eq!(name, "NOPE");
                assert_eq!(line, 5);
            }
            other => panic!("expected UndefinedConst, got {other:?}"),
        }
    }

    #[test]
    fn an_env_reference_works_in_a_step_operand_and_a_sandbox_path() {
        // Every stringly-typed leaf the const pass walks accepts it — there is no
        // per-key allowlist. A sandbox bind path is the sharpest case: it must be
        // absolute by the time bwrap sees it.
        let cfg = load_env(
            "sandbox box { network none; read_write \"@{env:WORKSPACE}/repo\" }\n\
             service s { sandbox box; work_dir \"@{env:WORKSPACE}\"; \
             trigger interval { every 1h } run { run_cmd \"true\" } }",
            &[("WORKSPACE", "/srv/work")],
        )
        .unwrap();
        assert_eq!(cfg.services[0].root.to_string_lossy(), "/srv/work");
        assert!(
            format!("{:?}", cfg.sandboxes[0]).contains("/srv/work/repo"),
            "sandbox path should be expanded: {:?}",
            cfg.sandboxes[0]
        );
    }

    #[test]
    fn a_run_injected_env_ref_now_faults_undefined_at_load() {
        // The lazy env is reversed — `@{env:AFKD_SCRATCH_DIR}` has ADR-0056's one
        // rule back, resolved against the daemon env or a hard `UndefinedEnv`, no name
        // exempt. With an empty `EnvLookup` it faults at load rather than deferring; the
        // config-value spelling for the scratch dir is now `@{run:scratch_dir}` (below).
        // Pinned to an empty env so the ambient `AFKD_SCRATCH_DIR` (this suite may itself
        // run under afkd) cannot resolve it — the fault is unconditional at load.
        let err = load_env(
            "sandbox box { network none; read_write \"@{env:AFKD_SCRATCH_DIR}\" }\n\
             service s { sandbox box; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
            &[],
        )
        .unwrap_err();
        match err {
            ConfigError::UndefinedEnv { name, .. } => assert_eq!(name, "AFKD_SCRATCH_DIR"),
            other => panic!("expected UndefinedEnv, got {other:?}"),
        }
        // The replacement spelling is a `@{run:…}` reference the const pass leaves
        // literal (`Reserved`), for the composer to late-bind at spawn.
        let cfg = load(
            "sandbox box { network none; read_write \"@{run:scratch_dir}\" }\n\
             service s { sandbox box; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_write"),
            vec!["@{run:scratch_dir}"],
            "the context ref is left literal for the composer, not resolved at load"
        );
    }

    #[test]
    fn a_non_injected_env_ref_in_a_sandbox_still_resolves_or_faults_at_load() {
        // The deferral is scoped to the run-injected set. Any OTHER `@{env:…}` in a
        // sandbox path keeps today's load-time behaviour — it resolves when set, and a
        // typo still faults `UndefinedEnv` when unset (never silently deferred).
        let cfg = load_env(
            "sandbox box { network none; read_write \"@{env:MY_ABS_DIR}\" }\n\
             service s { sandbox box; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
            &[("MY_ABS_DIR", "/srv/abs")],
        )
        .unwrap();
        assert_eq!(cfg.sandboxes[0].policy.list("read_write"), vec!["/srv/abs"]);

        let err = load_env(
            "sandbox box { network none; read_write \"@{env:MY_ABS_DIR}\" }\n\
             service s { sandbox box; trigger interval { every 1h } \
             run { run_cmd \"true\" } }",
            &[],
        )
        .unwrap_err();
        match err {
            ConfigError::UndefinedEnv { name, .. } => assert_eq!(name, "MY_ABS_DIR"),
            other => panic!("expected UndefinedEnv for a non-injected typo, got {other:?}"),
        }
    }

    #[test]
    fn a_non_injected_env_ref_in_a_step_operand_still_faults_at_load() {
        // The step-operand twin of the sandbox case above: now that run-injected refs
        // late-bind in EVERY position, a typo in one of those positions must still fault
        // `UndefinedEnv` at load rather than sliding through to run time as literal text.
        let err = load_env(
            "service s { work_dir \"/tmp\"; trigger interval { every 1h } \
             run { if is_file \"@{env:TYPO}/design.ok\" { run_cmd \"true\" } } }",
            &[],
        )
        .unwrap_err();
        match err {
            ConfigError::UndefinedEnv { name, .. } => assert_eq!(name, "TYPO"),
            other => panic!("expected UndefinedEnv for a non-injected typo, got {other:?}"),
        }
    }

    #[test]
    fn a_context_ref_survives_the_const_pass_in_every_position() {
        // (`work_dir` also carries the literal past `reject_relative_service_work_dir`,
        // which exempts the deferred ref.)
        let cfg = load_env(
            "service s { work_dir \"@{run:scratch_dir}/wd\"; \
             env { OUT \"@{run:scratch_dir}/out\" } \
             trigger interval { every 1h } \
             run { \
             if is_file \"@{run:scratch_dir}/design.ok\" { \
             run_cmd \"cat @{run:scratch_dir}/design.ok\" } } }",
            &[],
        )
        .unwrap();
        let svc = &cfg.services[0];
        assert_eq!(
            svc.root.to_string_lossy(),
            "@{run:scratch_dir}/wd",
            "work_dir must load, carrying the literal"
        );
        assert_eq!(svc.env[0].value, "@{run:scratch_dir}/out");
        let Step::If { guard, body, .. } = &svc.on_trigger[0] else {
            panic!("expected the `if`, got {:?}", svc.on_trigger[0]);
        };
        let Guard::Cmd(leaf) = guard else {
            panic!("expected a command guard");
        };
        assert_eq!(
            **leaf,
            Step::IsFile {
                path: "@{run:scratch_dir}/design.ok".into()
            }
        );
        assert_eq!(
            body[0],
            Step::RunCmd {
                cmd: "cat @{run:scratch_dir}/design.ok".into(),
                timeout: None,
                detached: false,
            }
        );
    }

    #[test]
    fn an_unset_variable_reported_in_collecting_mode_names_the_variable() {
        let outcome = ConfigLoader::builder()
            .loader(MemoryLoader::new().with(
                "afkd.conf",
                "service s { trigger kanban { repo \"a/b\"; token \"@{env:NOPE}\" } \
                 run { run_cmd \"true\" } }",
            ))
            .root("afkd.conf")
            .env(std::collections::HashMap::new())
            .load_collecting();
        let f = find(&outcome, |e| matches!(e, ConfigError::UndefinedEnv { .. }));
        assert!(f.error.card_message().contains("NOPE"), "{:?}", f.error);
        assert!(f.error.fix_note().contains("NOPE"), "{:?}", f.error);
    }

    // --- @NAME scalar, type preserved -----------------------------------------

    #[test]
    fn scalar_reference_preserves_the_downstream_type() {
        // `every @POLL` still reads as a duration downstream: the atom is textually
        // `6h` after substitution, so the trigger keeps a parseable value.
        let cfg = load(
            "const POLL 6h\n\
             service s { trigger interval { every @POLL } run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "every"), "6h");

        // `model @MODEL` yields the scalar `opus` on the agent's opaque settings.
        let cfg = load("const MODEL opus\nagent a { worker claude { model @MODEL } }").unwrap();
        assert_eq!(cfg.agents[0].settings.opt_scalar("model"), Some("opus"));
    }

    // --- @NAME list splice / flatten / compose --------------------------------

    #[test]
    fn list_reference_splices_flattens_and_composes() {
        // The ADR's trust-root example: two lists compose into a third, then splice
        // into `read_only` beside two appended literals — one flat, `@`-free list.
        let cfg = load(
            "const HOME \"/home/x\"\n\
             const TRUST_SYS \"/usr\" \"/bin\" \"/etc/ssl\"\n\
             const TRUST_USER \"@{HOME}/.config\" \"@{HOME}/.cache\"\n\
             const TRUST_BASE @TRUST_SYS @TRUST_USER\n\
             sandbox box { read_only @TRUST_BASE \"/etc/group\" \"/etc/passwd\"\nnetwork none }",
        )
        .unwrap();
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_only"),
            vec![
                "/usr",
                "/bin",
                "/etc/ssl",
                "/home/x/.config",
                "/home/x/.cache",
                "/etc/group",
                "/etc/passwd",
            ]
        );
    }

    // --- skills list splice (feedback B1) -------------------------------------

    #[test]
    fn skills_list_is_spliced_on_the_definition_and_the_override() {
        // A const skills list spliced into an agent definition lands on the typed
        // `Agent.skills` (not left literal to fault at engine skill-resolution).
        let cfg = load(
            "const CODE_SKILLS review lint\n\
             agent a { worker claude { skills @CODE_SKILLS } }",
        )
        .unwrap();
        assert_eq!(cfg.agents[0].skills, vec!["review", "lint"]);

        // The same const in a `run_agent` override's `worker { skills … }` lands on
        // the typed `AgentOverride.skills`.
        let cfg = load(
            "const CODE_SKILLS review lint\n\
             agent a { worker claude { model opus } }\n\
             workflow w { run_agent a { worker { skills @CODE_SKILLS } } }",
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent { over, .. } => {
                assert_eq!(over.skills, Some(vec!["review".into(), "lint".into()]));
            }
            other => panic!("expected a run_agent step, got {other:?}"),
        }
    }

    /// A lifecycle verb's `<name>` operand is an ordinary scalar slot, so a `@CONST`
    /// substitutes there — `resolve` runs before `validate`, so the *substituted*
    /// name is what the unknown-service check sees (ADR-0052 §8).
    #[test]
    fn a_const_service_name_substitutes_into_a_lifecycle_operand() {
        let cfg = load(
            "const NIGHTLY nightly\n\
             service nightly { trigger none run { run_cmd \"true\" } }\n\
             workflow w { afkd_stop @NIGHTLY }",
        )
        .unwrap();
        match &cfg.workflows[0].steps[0] {
            Step::AfkdLifecycle { target, .. } => {
                assert_eq!(*target, LifecycleTarget::Named("nightly".into()));
            }
            other => panic!("expected a lifecycle step, got {other:?}"),
        }

        // And an undefined const in that slot faults before the name check does.
        let o = collect("workflow w { afkd_stop @GHOST }");
        assert!(matches!(
            find(&o, |e| matches!(e, ConfigError::UndefinedConst { .. })).error,
            ConfigError::UndefinedConst { .. }
        ));
    }

    /// A `@CONST` reaches every command leaf of an `if` guard, through `not`, `&&`
    /// and `||` alike — the const walk descends the `Guard` tree (ADR-0053 §2), not
    /// just a single guard step.
    #[test]
    fn a_const_substitutes_into_every_leaf_of_a_compound_guard() {
        let cfg = load(
            "const A a.txt\nconst B b.txt\nconst C c.txt\n\
             workflow w { if is_file @A && not (is_file @B || is_file @C) { break } }",
        )
        .unwrap();
        let Step::If { guard, .. } = &cfg.workflows[0].steps[0] else {
            panic!("expected an if, got {:?}", cfg.workflows[0].steps[0]);
        };
        let paths = |g: &Guard| {
            let mut out = Vec::new();
            fn walk(g: &Guard, out: &mut Vec<String>) {
                match g {
                    Guard::Cmd(step) => match step.as_ref() {
                        Step::IsFile { path } => out.push(path.clone()),
                        other => panic!("expected is_file, got {other:?}"),
                    },
                    Guard::Not(inner) => walk(inner, out),
                    Guard::And(l, r) | Guard::Or(l, r) => {
                        walk(l, out);
                        walk(r, out);
                    }
                }
            }
            walk(g, &mut out);
            out
        };
        assert_eq!(paths(guard), vec!["a.txt", "b.txt", "c.txt"]);
    }

    // --- @{run:KEY} reserved namespace (ADR-0064) -----------------------------

    #[test]
    fn a_run_reference_in_a_comment_survives_literal() {
        // The const pass is vendor-blind (ADR-0006): it cannot tell `on_done` from
        // `on_claim`, so it leaves `@{run:…}` intact — no `UndefinedConst`, no resolve.
        // The vendor substitutes it at run end; here it must load clean and verbatim.
        let cfg = load(
            r#"service s { trigger ticker { on_done { comment "done in @{run:duration}" } } }"#,
        )
        .unwrap();
        let on_done = cfg.services[0]
            .trigger
            .settings
            .block("on_done")
            .expect("on_done block");
        assert_eq!(
            on_done.opt_scalar("comment").expect("comment"),
            "done in @{run:duration}"
        );
    }

    #[test]
    fn a_run_reference_in_a_const_value_stays_literal() {
        // A `const c "@{run:x}"` value goes through `DefResolver`, which must also treat
        // `run:` as reserved — the const resolves to the verbatim reference text, not a
        // fault, so a comment referencing the const carries the literal `@{run:…}` on.
        let cfg = load(
            "const MSG \"cost @{run:cost}\"\n\
             service s { trigger ticker { on_done { comment \"@{MSG}\" } } }",
        )
        .unwrap();
        let on_done = cfg.services[0]
            .trigger
            .settings
            .block("on_done")
            .expect("on_done block");
        assert_eq!(
            on_done.opt_scalar("comment").expect("comment"),
            "cost @{run:cost}"
        );
    }

    #[test]
    fn a_bare_at_run_without_a_colon_is_an_ordinary_const_ref() {
        // Regression lock: `@run` (no colon) is a whole-atom const reference, unaffected
        // by the `run:` namespace — an undefined `run` const still faults as before.
        let err = load(r#"service s { trigger ticker { on_done { comment @run } } }"#).unwrap_err();
        assert!(
            matches!(err, ConfigError::UndefinedConst { ref name, .. } if name == "run"),
            "expected UndefinedConst(run), got {err:?}"
        );
    }

    // --- names fold case --------------------------------------

    /// The case that makes a PascalCase rename safe: an unqualified `@NAME` inside
    /// `service Afkd::Develop` still resolves `const afkd::PROMPTS`. Without the fold the
    /// outward walk misses every rung, falls out of `local_first`'s `unwrap_or_else`, and
    /// substitutes the literal token — silently, with no fault to read.
    #[test]
    fn an_unqualified_const_ref_resolves_across_the_namespace_case() {
        let cfg = load(
            r#"
            const afkd::PROMPTS /srv/prompts
            service Afkd::Develop {
              trigger interval { every 1h; note "@PROMPTS" }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "note"), "/srv/prompts");

        // The qualified spelling folds too, and the local-first capture still wins over a
        // global of the same name — the const chosen is the *namespaced* one.
        let cfg = load(
            r#"
            const PROMPTS /global
            const afkd::PROMPTS /local
            service Afkd::Develop {
              trigger interval { every 1h; note "@{AFKD::PROMPTS} @{PROMPTS}" }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "note"), "/local /local");
    }

    /// A map's *name* folds the same way, unqualified and qualified — while its **keys**
    /// stay data and never fold.
    #[test]
    fn a_map_reference_resolves_across_the_case_but_its_keys_do_not() {
        let cfg = load(
            r#"
            map afkd::REPOS {
              Blog  /srv/upper
              blog  /srv/lower
            }
            service Afkd::Develop {
              trigger interval { every 1h; note "@{repos:Blog} @{AFKD::Repos:blog}" }
              run { run_cmd "true" }
            }
            "#,
        )
        .unwrap();
        // Two entries, not one: `Blog` and `blog` are distinct keys of one map.
        assert_eq!(trigger_scalar(&cfg, "note"), "/srv/upper /srv/lower");

        // A key that really is absent still faults, naming the map **as declared** —
        // never as the reference spelled it, and never as a folded key.
        let out = collect(
            r#"
            map afkd::REPOS { blog /srv/blog }
            service Afkd::Develop {
              trigger interval { every 1h; note "@{repos:api}" }
              run { run_cmd "true" }
            }
            "#,
        );
        let finding = find(&out, |e| matches!(e, ConfigError::UndefinedMapKey { .. }));
        assert!(
            matches!(&finding.error, ConfigError::UndefinedMapKey { map, key, .. }
                if map == "afkd::REPOS" && key == "api"),
            "got {:?}",
            finding.error
        );
    }

    /// Environment variable names are POSIX, not DSL names: `@{env:PATH}` and
    /// `@{env:path}` are two lookups, whatever a `map` name does.
    #[test]
    fn env_references_do_not_fold() {
        let cfg = load_env(
            r#"service s { trigger interval { every 1h; note "@{env:PATH}/@{env:path}" }
               run { run_cmd "true" } }"#,
            &[("PATH", "/upper"), ("path", "/lower")],
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "note"), "/upper//lower");

        // And an unset lower-case twin is undefined rather than folded onto the set one.
        let err = load_env(
            r#"service s { trigger interval { every 1h; note "@{env:path}" }
               run { run_cmd "true" } }"#,
            &[("PATH", "/upper")],
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::UndefinedEnv { name, .. } if name == "path"),
            "got {err:?}"
        );

        // `env:` is a **form**, matched before any fold (ADR-0072 §1), so `@{ENV:PATH}` is
        // not an environment lookup at all — it is a read of a map named `ENV`, and with
        // none declared it is an undefined *const*, exactly as it is today.
        let err = load_env(
            r#"service s { trigger interval { every 1h; note "@{ENV:PATH}" }
               run { run_cmd "true" } }"#,
            &[("PATH", "/upper")],
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::UndefinedConst { name, .. } if name == "ENV:PATH"),
            "got {err:?}"
        );
    }

    /// The other side of decision 11: a map's *name* folds, so `map ENV` shadows the
    /// `@{env:…}` namespace exactly as `map env` does — map first, then the environment.
    /// The fold reaches this case, so the shadowing warning has to reach it too (asserted
    /// beside `a_map_named_env_warns` in `validate.rs`).
    #[test]
    fn a_map_named_env_in_another_case_still_shadows_the_environment() {
        let cfg = load_env(
            r#"
            map ENV { AFKD_X shadowed }
            service s {
              trigger interval { every 1h; note "@{env:AFKD_X}/@{env:PATH}" }
              run { run_cmd "true" }
            }
            "#,
            &[("AFKD_X", "real"), ("PATH", "/upper")],
        )
        .unwrap();
        // The map's key wins over the real variable; a key the map lacks still falls
        // through to the environment.
        assert_eq!(trigger_scalar(&cfg, "note"), "shadowed//upper");
    }

    /// Two consts in one namespace whose names fold alike are one const: the second is a
    /// `DuplicateConst` naming both spellings and both lines, and the **first** is the
    /// one that resolves.
    #[test]
    fn two_consts_differing_only_in_case_are_one_const() {
        let out = collect(
            "const foo::PROMPTS /first\nconst foo::prompts /second\n\
             service s { trigger interval { every 1h } run { run_cmd \"true\" } }\n",
        );
        let finding = find(&out, |e| matches!(e, ConfigError::DuplicateConst { .. }));
        assert!(
            matches!(&finding.error, ConfigError::DuplicateConst { name, first_name, first_line, second_line }
                if first_name == "foo::PROMPTS" && name == "foo::prompts"
                    && (*first_line, *second_line) == (1, 2)),
            "got {:?}",
            finding.error
        );
    }

    /// A `ConstCycle` must never print a folded key: the registries stay keyed on the
    /// declared literal, so the cycle names the consts exactly as they were written even
    /// when the references reach them in another case.
    #[test]
    fn a_cycle_across_the_case_names_the_declared_spellings() {
        let out = collect(
            r#"
            const Afkd::A "@{afkd::B}"
            const Afkd::B "@{AFKD::A}"
            service s { trigger interval { every 1h } run { run_cmd "true" } }
            "#,
        );
        let finding = find(&out, |e| matches!(e, ConfigError::ConstCycle { .. }));
        match &finding.error {
            ConfigError::ConstCycle { names, .. } => {
                assert!(
                    names.iter().all(|n| n.starts_with("Afkd::")),
                    "the cycle must name the declared spellings, got {names:?}"
                );
                assert_eq!(names.len(), 2, "{names:?}");
            }
            other => panic!("expected ConstCycle, got {other:?}"),
        }
    }

    /// An unknown const namespace still faults across the fold, and its did-you-mean is
    /// offered in the **declared** spelling.
    #[test]
    fn an_unknown_const_namespace_hints_the_declared_spelling() {
        let err = load(
            r#"
            const Afkd::PROMPTS /srv
            service s { trigger interval { every 1h; note "@{afkdd::PROMPTS}" }
              run { run_cmd "true" } }
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownNamespace {
                kind,
                namespace,
                suggestion,
                ..
            } => {
                assert_eq!((kind, namespace.as_str()), ("const", "afkdd"));
                assert_eq!(suggestion.as_deref(), Some("Afkd"));
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
    }

    // --- @{NAME} interpolation ------------------------------------------------

    #[test]
    fn interpolation_embeds_a_scalar_into_a_string() {
        // `work_dir "@{HOME}/afkd"` interpolates the scalar text, then `/afkd`.
        let cfg = load(
            "const HOME \"/home/x\"\n\
             service s { work_dir \"@{HOME}/afkd\"\n\
             trigger interval { every 1h } run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(
            cfg.services[0].root,
            std::path::PathBuf::from("/home/x/afkd")
        );

        // A whole-string `@{TOK}` interpolates to just the token text.
        let cfg = load(
            "const TOK abc123\n\
             service s { trigger interval { every 1h\ntoken \"@{TOK}\" } \
             run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "token"), "abc123");
    }

    // --- @@{ escape -----------------------------------------------------------

    #[test]
    fn double_at_escapes_a_literal_open_brace() {
        // `@@{U}` yields the literal `@{U}` with no interpolation and no fault.
        let cfg = load(
            "const U up\n\
             service s { trigger interval { every 1h\nnote \"@@{U}\" } \
             run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "note"), "@{U}");
    }

    // --- whole-atom vs literal ------------------------------------------------

    #[test]
    fn only_a_whole_atom_reference_is_substituted() {
        // A defined `@NAME` resolves; every glued form stays literal (regression
        // lock that the reference rule is whole-atom only).
        let cfg = load(
            "const NAME x\n\
             service s { trigger interval { every 1h\n\
             hit @NAME\nmiss1 @NAME/x\nmiss2 git@github.com\nmiss3 path/@N } \
             run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(trigger_scalar(&cfg, "hit"), "x");
        assert_eq!(trigger_scalar(&cfg, "miss1"), "@NAME/x");
        assert_eq!(trigger_scalar(&cfg, "miss2"), "git@github.com");
        assert_eq!(trigger_scalar(&cfg, "miss3"), "path/@N");
    }

    // --- semantic faults ------------------------------------------------------

    #[test]
    fn a_duplicate_const_name_faults() {
        // Same file.
        assert!(matches!(
            load("const A 1\nconst A 2"),
            Err(ConfigError::DuplicateConst { .. })
        ));
        // Across an include (both directions collapse into one merged namespace).
        let loader = MemoryLoader::new()
            .with("main.conf", "const A 1\ninclude \"child.conf\"\n")
            .with("child.conf", "const A 2\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load()
            .unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateConst { .. }));
    }

    #[test]
    fn an_undefined_reference_faults_with_a_did_you_mean() {
        let o = collect(
            "const POLL 6h\n\
             service s { trigger interval { every @POLLL } run { run_cmd \"true\" } }",
        );
        match &find(&o, |e| matches!(e, ConfigError::UndefinedConst { .. })).error {
            ConfigError::UndefinedConst {
                name, suggestion, ..
            } => {
                assert_eq!(name, "POLLL");
                assert_eq!(suggestion.as_deref(), Some("POLL"));
            }
            other => panic!("expected UndefinedConst, got {other:?}"),
        }

        // `@{NOPE}` in a string is undefined too (no near name → no suggestion).
        let o = collect(
            "service s { trigger interval { every 1h note \"@{NOPE}\" } \
             run { run_cmd \"true\" } }",
        );
        assert!(o.errors.iter().any(
            |f| matches!(&f.error, ConfigError::UndefinedConst { name, suggestion, .. }
                if name == "NOPE" && suggestion.is_none())
        ));
    }

    #[test]
    fn a_self_reference_is_a_cycle() {
        let o = collect("const A @A\nagent x { worker claude { model @A } }");
        match &find(&o, |e| matches!(e, ConfigError::ConstCycle { .. })).error {
            ConfigError::ConstCycle { names, .. } => assert_eq!(names, &vec!["A".to_string()]),
            other => panic!("expected ConstCycle, got {other:?}"),
        }
    }

    #[test]
    fn a_mutual_reference_is_a_cycle_naming_the_members() {
        let o = collect("const A @B\nconst B @A\nagent x { worker claude { model @A } }");
        match &find(&o, |e| matches!(e, ConfigError::ConstCycle { .. })).error {
            ConfigError::ConstCycle { names, .. } => {
                let mut got = names.clone();
                got.sort();
                assert_eq!(got, vec!["A".to_string(), "B".to_string()]);
            }
            other => panic!("expected ConstCycle, got {other:?}"),
        }
    }

    #[test]
    fn a_const_referencing_a_const_resolves_to_a_fixpoint() {
        let cfg = load("const A x\nconst B @A\nagent a { worker claude { model @B } }").unwrap();
        assert_eq!(cfg.agents[0].settings.opt_scalar("model"), Some("x"));
    }

    #[test]
    fn a_list_const_in_a_single_value_slot_is_not_scalar() {
        // In a string interpolation.
        let o = collect(
            "const LIST a b\n\
             service s { trigger interval { every 1h note \"@{LIST}\" } \
             run { run_cmd \"true\" } }",
        );
        assert!(o.errors.iter().any(
            |f| matches!(&f.error, ConfigError::ConstNotScalar { name, .. } if name == "LIST")
        ));

        // In a step string operand (`run_cmd @LIST`).
        let o = collect(
            "const LIST a b\n\
             service s { trigger interval { every 1h } run { run_cmd @LIST } }",
        );
        assert!(o.errors.iter().any(
            |f| matches!(&f.error, ConfigError::ConstNotScalar { name, .. } if name == "LIST")
        ));
    }

    // --- declare-before-use (ADR-0051, the ADR-0061 §7 analog) ----------------

    #[test]
    fn a_body_reference_before_its_const_is_rejected() {
        // A whole-atom `@FOO` in a service body, ahead of the `const` line, is a
        // forward reference in merged order — a hard fault against the reference.
        let err = load(
            "service s { trigger interval { every @FOO } run { run_cmd \"true\" } }\n\
             const FOO 6h",
        )
        .unwrap_err();
        match err {
            ConfigError::ConstReferencedBeforeDeclared { name, .. } => assert_eq!(name, "FOO"),
            other => panic!("expected ConstReferencedBeforeDeclared, got {other:?}"),
        }

        // The `@{FOO}` interpolation form faults the same way (the other splice path).
        let err = load(
            "service s { trigger interval { every 1h note \"@{FOO}\" } \
             run { run_cmd \"true\" } }\n\
             const FOO 6h",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::ConstReferencedBeforeDeclared { ref name, .. } if name == "FOO"),
            "{err:?}"
        );
    }

    #[test]
    fn a_before_declared_finding_names_the_const_at_the_reference_line() {
        // In collecting mode the fault names `FOO` and locates at the reference's line
        // (line 2), not the const's — co-reporting like `UndefinedConst`.
        let o = collect(
            "const BAR 1h\n\
             service s { trigger interval { every @FOO } run { run_cmd \"true\" } }\n\
             const FOO 6h",
        );
        let f = find(&o, |e| {
            matches!(e, ConfigError::ConstReferencedBeforeDeclared { .. })
        });
        match &f.error {
            ConfigError::ConstReferencedBeforeDeclared { name, line } => {
                assert_eq!(name, "FOO");
                assert_eq!(*line, 2);
            }
            other => panic!("expected ConstReferencedBeforeDeclared, got {other:?}"),
        }
        assert_eq!(f.file, std::path::Path::new("afkd.conf"));
    }

    #[test]
    fn a_backward_reference_across_an_include_resolves() {
        // The rule is about *merged order*, not file identity: a const in a file
        // `include`d **before** the use is backward in merged order, so it resolves —
        // the config dir's "consts first, then include the services" pattern keeps working.
        let loader = MemoryLoader::new()
            .with(
                "main.conf",
                "include \"defs.conf\"\n\
                 service s { trigger interval { every @FOO } run { run_cmd \"true\" } }",
            )
            .with("defs.conf", "const FOO 6h\n");
        let cfg = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load()
            .unwrap();
        assert_eq!(
            cfg.services[0].trigger.settings.opt_scalar("every"),
            Some("6h")
        );
    }

    #[test]
    fn a_forward_reference_across_an_include_is_rejected() {
        // The mirror image: the use is in `main.conf` **before** the `include` that
        // splices the const in, so the const is later in merged order — rejected. Proves
        // the comparison spans the include graph, not just one file.
        let loader = MemoryLoader::new()
            .with(
                "main.conf",
                "service s { trigger interval { every @FOO } run { run_cmd \"true\" } }\n\
                 include \"defs.conf\"",
            )
            .with("defs.conf", "const FOO 6h\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load()
            .unwrap_err();
        assert!(
            matches!(err, ConfigError::ConstReferencedBeforeDeclared { ref name, .. } if name == "FOO"),
            "{err:?}"
        );
    }

    #[test]
    fn a_const_may_reference_a_later_const() {
        // Scope lock: the definition surface stays order-free. A `const` referencing a
        // later `const` resolves (the deliberate divergence from the body rule) — this
        // is what keeps mutual-cycle detection intact.
        let cfg = load(
            "const B @A\n\
             const A x\n\
             agent a { worker claude { model \"@{B}\" } }",
        )
        .unwrap();
        assert_eq!(cfg.agents[0].settings.opt_scalar("model"), Some("x"));
    }

    #[test]
    fn a_map_value_may_reference_a_later_const() {
        // The other definition-side surface: a `@{CONST}` inside a map value declared
        // before the const still resolves (order-free, like a const value).
        let cfg = load(
            "map repos { blog \"@{OWNER}/blog\" }\n\
             const OWNER marisa\n\
             service s { trigger interval { every 1h } run { run_cmd \"clone @{repos:blog}\" } }",
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "clone marisa/blog");
    }

    // --- corpus non-regression ------------------------------------------------

    #[test]
    fn an_at_free_config_is_unchanged_by_the_pass() {
        // A representative multi-construct config with no `@` and no `@{` loads to
        // the identical value it was written with — the always-on scan is a no-op.
        let src = "sandbox s { network none }\n\
                   agent a { worker k { model opus } }\n\
                   service svc { work_dir \"/abs\"\n\
                   trigger interval { every 1h\ntoken \"$HOME/x\" }\n\
                   env { A \"a/b:c\" }\n\
                   run { run_cmd \"echo hi\" } }";
        let cfg = load(src).unwrap();
        assert_eq!(cfg.services[0].root, std::path::PathBuf::from("/abs"));
        assert_eq!(trigger_scalar(&cfg, "token"), "$HOME/x");
        assert_eq!(cfg.services[0].env[0].value, "a/b:c");
        assert_eq!(cfg.agents[0].settings.opt_scalar("model"), Some("opus"));
    }

    // --- @{MAP:key} lookup (ADR-0061 §5) --------------------------------------

    /// The one run_cmd operand of the (single) loaded service.
    fn run_cmd(cfg: &Config) -> &str {
        match &cfg.services[0].on_trigger[0] {
            Step::RunCmd { cmd, .. } => cmd,
            other => panic!("expected a run_cmd, got {other:?}"),
        }
    }

    #[test]
    fn a_map_key_lookup_resolves_to_the_entry_value() {
        // `@{repos:blog}` interpolates the entry's value into the surrounding string.
        let cfg = load(
            "map repos { blog x }\n\
             service s { trigger interval { every 1h } run { run_cmd \"curl @{repos:blog}\" } }",
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "curl x");
    }

    #[test]
    fn a_map_value_env_reference_resolves_once() {
        // The entry's own `@{env:…}` is resolved by the same pass (not left literal).
        let cfg = load_env(
            "map repos { blog \"@{env:HOOK}\" }\n\
             service s { trigger interval { every 1h } run { run_cmd \"id @{repos:blog}\" } }",
            &[("HOOK", "s3cr3t")],
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "id s3cr3t");
    }

    #[test]
    fn a_map_value_const_reference_resolves() {
        // A `@{CONST}` inside a map value resolves through the same pass too.
        let cfg = load(
            "const OWNER marisa\n\
             map repos { blog \"@{OWNER}/blog\" }\n\
             service s { trigger interval { every 1h } run { run_cmd \"clone @{repos:blog}\" } }",
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "clone marisa/blog");
    }

    #[test]
    fn an_undefined_map_key_faults_with_a_did_you_mean() {
        // A near key earns a suggestion against the map's own keys.
        let o = collect(
            "map repos { blog x }\n\
             service s { trigger interval { every 1h } run { run_cmd \"@{repos:blogg}\" } }",
        );
        match &find(&o, |e| matches!(e, ConfigError::UndefinedMapKey { .. })).error {
            ConfigError::UndefinedMapKey {
                map,
                key,
                suggestion,
                ..
            } => {
                assert_eq!(map, "repos");
                assert_eq!(key, "blogg");
                assert_eq!(suggestion.as_deref(), Some("blog"));
            }
            other => panic!("expected UndefinedMapKey, got {other:?}"),
        }

        // A wild key earns no suggestion.
        let o = collect(
            "map repos { blog x }\n\
             service s { trigger interval { every 1h } run { run_cmd \"@{repos:zzzzzz}\" } }",
        );
        assert!(o.errors.iter().any(|f| matches!(
            &f.error,
            ConfigError::UndefinedMapKey { key, suggestion, .. }
                if key == "zzzzzz" && suggestion.is_none()
        )));
    }

    #[test]
    fn an_undefined_map_namespace_stays_an_undefined_const() {
        // A colon-name whose namespace is neither a defined map nor `env` is left to
        // the const path — regression lock that a non-map colon-name is untouched.
        let o = collect(
            "service s { trigger interval { every 1h } run { run_cmd \"@{nomap:blog}\" } }",
        );
        assert!(o.errors.iter().any(|f| matches!(
            &f.error,
            ConfigError::UndefinedConst { name, .. } if name == "nomap:blog"
        )));
    }

    #[test]
    fn a_map_env_shadows_then_falls_through() {
        // `map env` wins over a real env var of the same name (map first, §5); a key
        // absent from the map falls through to the real environment.
        let cfg = load_env(
            "map env { PRESENT fromMap }\n\
             service s { trigger interval { every 1h } \
             run { run_cmd \"@{env:PRESENT}/@{env:OTHER}\" } }",
            &[("PRESENT", "fromEnv"), ("OTHER", "fromEnv")],
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "fromMap/fromEnv");
    }

    #[test]
    fn a_multi_atom_map_value_is_not_scalar() {
        // A `@{MAP:key}` lives inside a string, so a >1-atom value has no single-value
        // form there — a `ConstNotScalar`, exactly as a list const in a string
        // (decided: multi-atom values are for `foreach`, not lookup).
        let o = collect(
            "map m { k a b }\n\
             service s { trigger interval { every 1h } run { run_cmd \"@{m:k}\" } }",
        );
        assert!(o.errors.iter().any(|f| matches!(
            &f.error,
            ConfigError::ConstNotScalar { name, .. } if name == "m:k"
        )));
    }

    // --- @ns::NAME / @{ns::NAME} namespaced references (ADR-0072 §2, §9) --------

    #[test]
    fn a_namespaced_scalar_and_list_const_splice() {
        // A scalar `const foo::REPO` splices its one atom at a bare-atom slot
        // (`work_dir @foo::REPO`) and at a quoted slot (`"@foo::REPO"`); a list
        // `const foo::TRUST` splices flat beside a literal, exactly as `@NAME` does.
        let cfg = load(
            "const foo::REPO \"/srv/x\"\n\
             const foo::TRUST \"/a\" \"/b\"\n\
             sandbox box { read_only @foo::TRUST \"/c\"\nnetwork none }\n\
             service s { work_dir @foo::REPO; sandbox box; env { R \"@foo::REPO\" }\n\
             trigger interval { every 1h } run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(cfg.services[0].root.to_string_lossy(), "/srv/x"); // bare atom
        assert_eq!(cfg.services[0].env[0].value, "/srv/x"); // quoted atom
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_only"),
            vec!["/a", "/b", "/c"], // list splice flattens beside the literal
        );
    }

    #[test]
    fn a_namespaced_const_interpolates_in_a_string() {
        // `@{foo::REPO}` interpolates the scalar into surrounding text, composing
        // with the characters on either side.
        let cfg = load(
            "const foo::REPO \"/srv/x\"\n\
             service s { trigger interval { every 1h } \
             run { run_cmd \"pre-@{foo::REPO}-post\" } }",
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "pre-/srv/x-post");
    }

    #[test]
    fn reserved_single_colon_forms_still_classify_beside_a_namespaced_ref() {
        // The `::`-before-`:` rule (§1). One operand mixes an env lookup, a
        // reserved `run:` (left literal), a map row, a namespaced const, and — the
        // disjointness edge — `@{env::TOKEN}` which is the *const* `env::TOKEN`, not an
        // environment lookup, because `::` classifies before `env:`.
        let cfg = load_env(
            "const foo::TAG v2\n\
             const env::TOKEN abc\n\
             map COLORS { primary \"#fff\" }\n\
             service s { trigger interval { every 1h } \
             run { run_cmd \"@{env:HOME}|@{run:scratch_dir}|@{COLORS:primary}|@{foo::TAG}|@{env::TOKEN}\" } }",
            &[("HOME", "/home/me")],
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "/home/me|@{run:scratch_dir}|#fff|v2|abc");
    }

    #[test]
    fn a_namespaced_map_row_reads_through_the_double_colon() {
        // `@{foo::COLORS:primary}` splits `::` off first, then the surviving `:`
        // splits map from key (§9). The adversarial `@{GLYPH:a::b}` proves a `::`
        // *inside a key* stays on the map path — its first colon is lone, so the whole
        // `a::b` is the key of the global map `GLYPH`.
        let cfg = load(
            "map foo::COLORS { primary \"#fff\" }\n\
             map GLYPH { a::b \"★\" }\n\
             service s { trigger interval { every 1h } \
             run { run_cmd \"@{foo::COLORS:primary}/@{GLYPH:a::b}\" } }",
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "#fff/★");
    }

    #[test]
    fn unknown_namespace_vs_unknown_name_in_a_known_namespace() {
        // An undefined namespace faults `UnknownNamespace` (step 2's error, named
        // for the *namespace*); an absent name in a *known* namespace is the ordinary
        // `UndefinedConst`. Step 4 fills both suggestion slots: a typo'd namespace hints
        // the nearest *namespace*, a typo'd name hints the nearest whole `ns::name`
        // segment-wise — the decoy `bar::buildr` (exact name, far namespace) is refused.
        let o = collect(
            "const foo::REPO \"/srv/x\"\n\
             const foo::builder \"b\"\n\
             const bar::buildr \"decoy\"\n\
             const fzz::X \"x\"\n\
             service s { trigger interval { every 1h } run { \
             run_cmd \"@zzz::REPO\"\n\
             run_cmd \"@qqqqqq::REPO\"\n\
             run_cmd \"@foo::MISSING\"\n\
             run_cmd \"@foo::buildr\" } }",
        );
        // Namespace `zzz` is unknown; the only within-bound known namespace is
        // `fzz` (one edit), so it wins over the three-edit `foo`/`bar`.
        match &find(
            &o,
            |e| matches!(e, ConfigError::UnknownNamespace { namespace, .. } if namespace == "zzz"),
        )
        .error
        {
            ConfigError::UnknownNamespace {
                kind,
                namespace,
                name,
                suggestion,
                ..
            } => {
                assert_eq!(*kind, "const");
                assert_eq!(namespace, "zzz");
                assert_eq!(name, "REPO");
                assert_eq!(suggestion.as_deref(), Some("fzz"));
            }
            other => panic!("expected UnknownNamespace, got {other:?}"),
        }
        // …and a far namespace earns no namespace hint.
        assert!(o.errors.iter().any(|f| matches!(
            &f.error,
            ConfigError::UnknownNamespace { namespace, suggestion, .. }
                if namespace == "qqqqqq" && suggestion.is_none()
        )));
        // A name absent from a known namespace stays `UndefinedConst`.
        assert!(o.errors.iter().any(|f| matches!(
            &f.error,
            ConfigError::UndefinedConst { name, .. } if name == "foo::MISSING"
        )));
        // `@foo::buildr` hints the whole `foo::builder` (namespace exact, name
        // one edit), and the exact-name decoy `bar::buildr` in a far namespace loses.
        assert!(o.errors.iter().any(|f| matches!(
            &f.error,
            ConfigError::UndefinedConst { name, suggestion, .. }
                if name == "foo::buildr" && suggestion.as_deref() == Some("foo::builder")
        )));
    }

    #[test]
    fn a_deep_unknown_namespace_blames_the_first_unresolvable_prefix() {
        // The registry is prefix-closed, so `a` and `a::b` are real nodes even
        // though only their descendants hold consts, and the fault names the
        // first step that is *not* real.
        let o = collect(
            "const a::b::name \"n\"\n\
             const a::b::deep::X \"x\"\n\
             const a::sib::name \"s\"\n\
             const top::X \"t\"\n\
             service s { trigger interval { every 1h } run { \
             run_cmd \"@a::b::typo::x\"\n\
             run_cmd \"@a::b::nmae\"\n\
             run_cmd \"@a::bb::name\"\n\
             run_cmd \"@aa::b::name\"\n\
             run_cmd \"@a::Y\" } }",
        );
        let unknown_ns = |ns: &str| match &find(
            &o,
            |e| matches!(e, ConfigError::UnknownNamespace { namespace, .. } if namespace == ns),
        )
        .error
        {
            ConfigError::UnknownNamespace {
                name, suggestion, ..
            } => (name.clone(), suggestion.clone()),
            other => panic!("expected UnknownNamespace for {ns}, got {other:?}"),
        };

        // `a` and `a::b` are real, so `a::b::typo` is blamed — not the bare
        // segment, not the whole path. Its only sibling (`a::b::deep`) is four edits
        // away, so no hint is invented.
        let (name, suggestion) = unknown_ns("a::b::typo");
        assert_eq!(name, "x", "the bare tail is unchanged");
        assert_eq!(suggestion, None);
        // A typo in the *last* segment is not a namespace fault at all — the
        // namespace resolves, and the undefined name hints the whole corrected path.
        assert!(
            o.errors.iter().any(|f| matches!(
                &f.error,
                ConfigError::UndefinedConst { name, suggestion, .. }
                    if name == "a::b::nmae" && suggestion.as_deref() == Some("a::b::name")
            )),
            "{:?}",
            o.errors,
        );
        // A typo in a *middle* segment blames that prefix and hints its sibling
        // — a namespace, never a whole `ns::name`.
        assert_eq!(unknown_ns("a::bb"), ("name".into(), Some("a::b".into())));
        // A typo in the *first* segment blames one segment and hints the
        // nearest top-level namespace; `top` is far, so `a` wins.
        assert_eq!(unknown_ns("aa"), ("name".into(), Some("a".into())));
        // A reference into a real-but-def-less intermediate namespace is the
        // ordinary undefined-name fault: everything in `a::Y`'s namespace is real.
        assert!(
            o.errors.iter().any(|f| matches!(
                &f.error,
                ConfigError::UndefinedConst { name, .. } if name == "a::Y"
            )),
            "{:?}",
            o.errors,
        );
        assert_eq!(
            o.errors
                .iter()
                .filter(|f| matches!(&f.error, ConfigError::UnknownNamespace { .. }))
                .count(),
            3,
            "exactly the three deep namespace faults: {:?}",
            o.errors,
        );
    }

    #[test]
    fn a_deep_map_namespace_is_judged_against_the_map_registry_alone() {
        // The map arm folds the same §3 walk, still kind-scoped: `ax::b` is a real
        // *const* node and no map node at all, so the map reference is blamed at its
        // very first segment and hinted from the map registry's top level.
        let o = collect(
            "const ax::b::X \"x\"\n\
             map ap::COLORS { primary \"#fff\" }\n\
             map ap::deep::GLYPH { star \"★\" }\n\
             service s { trigger interval { every 1h } run { \
             run_cmd \"@{ax::b::COLORS:primary}\"\n\
             run_cmd \"@{ap::dep::GLYPH:star}\" } }",
        );
        assert!(
            o.errors.iter().any(|f| matches!(
                &f.error,
                ConfigError::UnknownNamespace { kind, namespace, name, suggestion, .. }
                    if *kind == "map"
                        && namespace == "ax"
                        && name == "COLORS"
                        && suggestion.as_deref() == Some("ap")
            )),
            "{:?}",
            o.errors,
        );
        // …and a deep map namespace typo blames the prefix and hints its sibling.
        assert!(
            o.errors.iter().any(|f| matches!(
                &f.error,
                ConfigError::UnknownNamespace { kind, namespace, suggestion, .. }
                    if *kind == "map"
                        && namespace == "ap::dep"
                        && suggestion.as_deref() == Some("ap::deep")
            )),
            "{:?}",
            o.errors,
        );
    }

    #[test]
    fn a_cross_namespace_reference_cycle_faults_at_load() {
        // A cycle across namespaces is a load-time `ConstCycle` (never a runtime
        // surprise) — cycle detection keys by the full literal, so `foo::A` ⇄ `bar::B`
        // closes like any same-namespace cycle.
        let err = load(
            "const foo::A \"@bar::B\"\n\
             const bar::B \"@foo::A\"\n\
             service s { trigger interval { every 1h } run { run_cmd \"@foo::A\" } }",
        )
        .unwrap_err();
        match err {
            ConfigError::ConstCycle { names, .. } => {
                assert!(names.contains(&"foo::A".to_string()), "{names:?}");
                assert!(names.contains(&"bar::B".to_string()), "{names:?}");
            }
            other => panic!("expected ConstCycle, got {other:?}"),
        }

        // And a lone undefined name in a known namespace faults at load, not poll.
        let err = load(
            "const foo::A x\n\
             service s { trigger interval { every 1h } run { run_cmd \"@foo::MISSING\" } }",
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::UndefinedConst { name, .. } if name == "foo::MISSING"),
            "{err:?}",
        );
    }

    #[test]
    fn at_escape_and_malformed_namespaced_forms_survive_literal() {
        // `@@{` escapes to a literal `@{`, so `@@{foo::REPO}` is text, never a
        // reference — no fault.
        let cfg = load(
            "const foo::REPO \"/srv/x\"\n\
             service s { trigger interval { every 1h } run { run_cmd \"@@{foo::REPO}\" } }",
        )
        .unwrap();
        assert_eq!(run_cmd(&cfg), "@{foo::REPO}");

        // A **syntactically malformed** qualified form (an empty or non-ident segment)
        // is not a valid reference and not a new error class: it degrades to the
        // *ordinary* `UndefinedConst` it is today — never `UnknownNamespace`, never a
        // parse fault — and its literal `@{…}` text survives best-effort. A
        // *well-formed* deep reference is a different story, asserted below.
        let o = collect(
            "service s { trigger interval { every 1h } \
             run { run_cmd \"@{foo::} @{::X} @{a:::b} @{a::b:c::d}\" } }",
        );
        for bad in ["foo::", "::X", "a:::b", "a::b:c::d"] {
            assert!(
                o.errors.iter().any(|f| matches!(
                    &f.error,
                    ConfigError::UndefinedConst { name, .. } if name == bad
                )),
                "expected UndefinedConst for {bad}: {:?}",
                o.errors,
            );
        }
        assert!(
            !o.errors
                .iter()
                .any(|f| matches!(&f.error, ConfigError::UnknownNamespace { .. })),
            "a malformed form must not raise UnknownNamespace: {:?}",
            o.errors,
        );

        // Nesting is uncapped (ADR-0073 §1), so `a::b::c` is no longer malformed: it is
        // a well-formed reference into the namespace `a::b`, which this const-free
        // config never declares — an honest `UnknownNamespace`, not a literal survivor.
        // The blamed prefix is `a` (ADR-0073 §3): with no const at all, the very first
        // segment already names nothing, so there is nothing real to walk past.
        let o =
            collect("service s { trigger interval { every 1h } run { run_cmd \"@{a::b::c}\" } }");
        assert!(
            o.errors.iter().any(|f| matches!(
                &f.error,
                ConfigError::UnknownNamespace { namespace, .. } if namespace == "a"
            )),
            "expected UnknownNamespace for a deep reference: {:?}",
            o.errors,
        );
    }

    #[test]
    fn a_namespaced_map_in_an_unknown_namespace_faults() {
        // §9 coherence: `@{zzz::MAP:k}` where no `map` declares `zzz` is
        // `UnknownNamespace{kind:"map"}`, symmetric with the const form. No AC
        // exercises this, but the map dispatch mirrors the const one.
        let o = collect(
            "map foo::COLORS { primary \"#fff\" }\n\
             service s { trigger interval { every 1h } run { run_cmd \"@{zzz::COLORS:primary}\" } }",
        );
        assert!(
            o.errors.iter().any(|f| matches!(
                &f.error,
                ConfigError::UnknownNamespace { kind, namespace, .. }
                    if *kind == "map" && namespace == "zzz"
            )),
            "{:?}",
            o.errors,
        );
    }

    // --- scope-aware lookup (ADR-0072 §3) --------------------------------------

    /// The first `run_cmd` of the `i`th loaded service — the scope tests load several
    /// services at once so one config can be read from several vantage points.
    fn svc_cmd(cfg: &Config, i: usize) -> &str {
        match &cfg.services[i].on_trigger[0] {
            Step::RunCmd { cmd, .. } => cmd,
            other => panic!("expected a run_cmd, got {other:?}"),
        }
    }

    #[test]
    fn an_unqualified_reference_resolves_in_its_own_namespace() {
        // Each writes `@{GREET}` / `@SKILLS` unqualified from inside `foo`, and each
        // must find the `foo::…` const without repeating the namespace. The values are
        // wide/combining/non-ASCII on purpose: substitution is textual over `char`s, so
        // a multi-byte value is where a byte-index slip would show.
        let cfg = load(
            "const foo::GREET \"gōd dag ★ — 日本語\"\n\
             const foo::ROOT \"/srv/データ\"\n\
             const foo::SKILLS review lint\n\
             sandbox foo::box { read_write \"@{ROOT}/w\"\nnetwork none }\n\
             agent foo::a { worker claude { model opus\nskills @SKILLS } }\n\
             workflow foo::w { run_agent a { prompt \"@{GREET}\" } }\n\
             service foo::bosse { work_dir \"@{ROOT}\"; sandbox box\n\
               trigger interval { every 1h }\n\
               run { run_cmd \"echo @{GREET}\" } }",
        )
        .unwrap();
        assert_eq!(svc_cmd(&cfg, 0), "echo gōd dag ★ — 日本語"); // a step operand
        assert_eq!(cfg.services[0].root.to_string_lossy(), "/srv/データ"); // work_dir
        assert_eq!(
            cfg.sandboxes[0].policy.list("read_write"),
            vec!["/srv/データ/w"]
        );
        assert_eq!(cfg.agents[0].skills, vec!["review", "lint"]); // typed skills splice
        match &cfg.workflows[0].steps[0] {
            Step::RunAgent { over, .. } => match &over.prompt {
                Prompt::Inline(p) => assert_eq!(p, "gōd dag ★ — 日本語"),
                other => panic!("expected an inline prompt, got {other:?}"),
            },
            other => panic!("expected a run_agent step, got {other:?}"),
        }
    }

    #[test]
    fn an_unqualified_reference_falls_back_to_the_global_const() {
        // No `foo::GREET` exists, so the same unqualified reference inside `foo`
        // reads the global one — the fallback half of §3.
        let cfg = load(
            "const GREET \"gōd dag ★\"\n\
             service foo::bosse { trigger interval { every 1h } \
             run { run_cmd \"echo @{GREET}\" } }",
        )
        .unwrap();
        assert_eq!(svc_cmd(&cfg, 0), "echo gōd dag ★");
    }

    #[test]
    fn a_local_const_shadows_a_global_of_the_same_name() {
        // A local `foo::GREET` wins over a
        // global `GREET` for every unqualified reference inside `foo`, and there is no
        // spelling for "the global one" from in there. That is decided and recorded in
        // ADR-0072's *Consequences* — this test exists so it can never be
        // re-diagnosed as a bug. Read from three vantage points in **one** load, which
        // also proves the capture does not leak into a sibling namespace or global
        // scope.
        let cfg = load(
            "const GREET \"global ★\"\n\
             const foo::GREET \"local ★\"\n\
             service foo::inside { trigger interval { every 1h } run { run_cmd \"@{GREET}\" } }\n\
             service bar::sibling { trigger interval { every 1h } run { run_cmd \"@{GREET}\" } }\n\
             service plain { trigger interval { every 1h } run { run_cmd \"@{GREET}\" } }",
        )
        .unwrap();
        assert_eq!(svc_cmd(&cfg, 0), "local ★"); // inside `foo`: captured
        assert_eq!(svc_cmd(&cfg, 1), "global ★"); // a sibling namespace: untouched
        assert_eq!(svc_cmd(&cfg, 2), "global ★"); // global scope: untouched
    }

    #[test]
    fn a_const_value_resolves_in_the_consts_own_namespace() {
        // The scope is the **defining** const's, not the reference site's. Both
        // `foo::A` and the global `C` are read from a bare (global) service, yet
        // `foo::A`'s own `@{B}` finds `foo::B` while `C`'s finds the global `B`.
        let cfg = load(
            "const foo::A \"@{B}\"\n\
             const foo::B \"local ★\"\n\
             const B \"global ★\"\n\
             const C \"@{B}\"\n\
             service s { trigger interval { every 1h } \
             run { run_cmd \"@{foo::A}|@{C}\" } }",
        )
        .unwrap();
        assert_eq!(svc_cmd(&cfg, 0), "local ★|global ★");
    }

    #[test]
    fn an_unqualified_map_reference_is_local_first() {
        // `@{MAP:key}` follows the same rule at both spellings — and a map entry's
        // own value resolves in the **map's** namespace, exactly as a const's does.
        let cfg = load(
            "map foo::M { k \"local ★\" }\n\
             map M { k \"global ★\" }\n\
             const GREET \"global 日本語\"\n\
             const foo::GREET \"local 日本語\"\n\
             map foo::N { k \"@{GREET}\" }\n\
             service foo::inside { trigger interval { every 1h } \
               run { run_cmd \"@{M:k}|@{N:k}\" } }\n\
             service plain { trigger interval { every 1h } \
               run { run_cmd \"@{M:k}|@{foo::M:k}\" } }",
        )
        .unwrap();
        // Inside `foo`: the unqualified map is `foo::M`, and `foo::N`'s entry value
        // resolves its unqualified `@{GREET}` in `foo` too.
        assert_eq!(svc_cmd(&cfg, 0), "local ★|local 日本語");
        // From global scope: the unqualified map is the global one, and the qualified
        // spelling still reaches the local — a qualified reference never falls back.
        assert_eq!(svc_cmd(&cfg, 1), "global ★|local ★");
    }

    #[test]
    fn the_reserved_forms_are_unchanged_inside_a_namespace() {
        // The new scope step runs *after* the `::`-before-`:` classification, so
        // every reserved form still behaves as it does globally when the reference sits
        // inside a namespace: `@{env:…}` reads the environment, `@{run:…}` stays
        // literal, `@{GLYPH:a::b}` keeps a `::` *inside a key* on the map path, and
        // `@{env::TOKEN}` is the const `env::TOKEN`, not a variable.
        //
        // The genuinely new corner is the last pair: a local `map foo::env` captures
        // the unqualified `env` map inside `foo`, so `@{env:OTHER}` reads the map row —
        // but a key the map lacks still falls through to the **real** environment,
        // because the fall-through is keyed on the *written* token.
        let cfg = load_env(
            "const env::TOKEN abc\n\
             map GLYPH { a::b \"★\" }\n\
             map foo::env { OTHER \"shadowed ★\" }\n\
             service foo::s { trigger interval { every 1h } run { run_cmd \
             \"@{env:HOME}|@{run:scratch_dir}|@{GLYPH:a::b}|@{env::TOKEN}|@{env:OTHER}\" } }",
            &[("HOME", "/home/me"), ("OTHER", "from-the-environment")],
        )
        .unwrap();
        assert_eq!(
            svc_cmd(&cfg, 0),
            "/home/me|@{run:scratch_dir}|★|abc|shadowed ★",
        );
    }

    #[test]
    fn same_named_consts_in_two_namespaces_never_alias() {
        // The memo key is the **resolved** full name, so the same unqualified
        // spelling read from two namespaces in one load resolves to two different
        // consts. A memo keyed by the written spelling would hand the second reference
        // the first's text.
        let cfg = load(
            "const foo::V \"α — first\"\n\
             const bar::V \"β — second\"\n\
             service foo::s { trigger interval { every 1h } run { run_cmd \"@{V}\" } }\n\
             service bar::t { trigger interval { every 1h } run { run_cmd \"@{V}\" } }",
        )
        .unwrap();
        assert_eq!(svc_cmd(&cfg, 0), "α — first");
        assert_eq!(svc_cmd(&cfg, 1), "β — second");
    }

    #[test]
    fn a_reference_cycle_faults_within_and_across_namespaces() {
        // Cycle detection survives the local-first step in both directions —
        // within one namespace (both references unqualified and captured)…
        let err = load(
            "const foo::A \"@{B}\"\n\
             const foo::B \"@{A}\"\n\
             service s { trigger interval { every 1h } run { run_cmd \"@{foo::A}\" } }",
        )
        .unwrap_err();
        match err {
            ConfigError::ConstCycle { names, .. } => {
                assert!(names.contains(&"foo::A".to_string()), "{names:?}");
                assert!(names.contains(&"foo::B".to_string()), "{names:?}");
            }
            other => panic!("expected ConstCycle, got {other:?}"),
        }

        // …and across them, closed by an unqualified reference that **fell back** to
        // the global (`foo::A` is not declared, so `foo::B`'s `@{A}` is the global `A`).
        let err = load(
            "const A \"@{foo::B}\"\n\
             const foo::B \"@{A}\"\n\
             service s { trigger interval { every 1h } run { run_cmd \"@{A}\" } }",
        )
        .unwrap_err();
        match err {
            ConfigError::ConstCycle { names, .. } => {
                assert!(names.contains(&"A".to_string()), "{names:?}");
                assert!(names.contains(&"foo::B".to_string()), "{names:?}");
            }
            other => panic!("expected ConstCycle, got {other:?}"),
        }
    }

    #[test]
    fn a_later_declared_local_const_captures_and_faults_before_declared() {
        // Scope selection happens **first**, and ADR-0051's
        // declare-before-use rule is then applied to the const the scope chose. So an
        // unqualified `@{X}` inside `foo` binds to the later-declared `foo::X` and
        // faults — it does *not* silently fall back to the global `X` declared above
        // it, which would make declaration order change what a name *means*.
        // The fault names the resolved `foo::X`, the const actually declared late.
        let err = load(
            "const X \"global ★\"\n\
             service foo::s { trigger interval { every 1h } run { run_cmd \"@{X}\" } }\n\
             const foo::X \"local ★\"",
        )
        .unwrap_err();
        match err {
            ConfigError::ConstReferencedBeforeDeclared { name, .. } => {
                assert_eq!(name, "foo::X");
            }
            other => panic!("expected ConstReferencedBeforeDeclared, got {other:?}"),
        }
    }

    // --- n-segment namespaces (ADR-0073 §1, §2) ---------------------------------

    #[test]
    fn a_deep_qualified_reference_resolves() {
        // All three qualified spellings reach a definition nested two levels
        // deep, read from **global** scope — a qualified reference is absolute (§2),
        // so no walk is involved. Values are wide/combining/non-ASCII: substitution is
        // textual over `char`s, so a byte-index slip in the widened `rfind("::")`
        // split would show up here.
        let cfg = load(
            "const a::b::NAME \"gōd dag ★ — 日本語\"\n\
             const a::b::ROOT \"/srv/データ\"\n\
             map a::b::M { k \"★ 日本語\" }\n\
             service s { work_dir @a::b::ROOT\n\
               trigger interval { every 1h } \
               run { run_cmd \"@{a::b::NAME}|@{a::b::M:k}\" } }",
        )
        .unwrap();
        // The bare whole-atom spelling (`@a::b::ROOT`) at a `work_dir` slot, and both
        // braced spellings interpolated into surrounding text.
        assert_eq!(cfg.services[0].root.to_string_lossy(), "/srv/データ");
        assert_eq!(svc_cmd(&cfg, 0), "gōd dag ★ — 日本語|★ 日本語");
    }

    #[test]
    fn an_unqualified_reference_walks_the_enclosing_path_outward() {
        // From inside `a::b::c` (the referencing service is `a::b::c::svc`, so
        // its scope is the *parent* path `a::b::c`), an unqualified `@{X}` tries
        // `a::b::c::X`, then `a::b::X`, then `a::X`, then the global `X` — one rung
        // per assertion, peeled from the inside out. The five loads together prove
        // both halves of §2: every rung is reachable, and a nearer one shadows a
        // farther one (each earlier `X` disappears before the next wins).
        let svc = "service a::b::c::svc { trigger interval { every 1h } \
                   run { run_cmd \"echo @{X}\" } }";
        let rungs = [
            "const a::b::c::X \"innermost ★\"",
            "const a::b::X \"middle ★\"",
            "const a::X \"outer ★\"",
            "const X \"global ★\"",
        ];
        for (i, want) in ["innermost ★", "middle ★", "outer ★", "global ★"]
            .into_iter()
            .enumerate()
        {
            // Every rung from `i` outward is declared; the nearest one must win.
            let src = format!("{}\n{svc}", rungs[i..].join("\n"));
            let cfg = load(&src).unwrap();
            assert_eq!(svc_cmd(&cfg, 0), format!("echo {want}"), "rung {i}");
        }

        let err = load(svc).unwrap_err();
        assert!(
            matches!(&err, ConfigError::UndefinedConst { name, .. } if name == "X"),
            "{err:?}",
        );
    }

    #[test]
    fn classify_ns_splits_at_the_last_colon_pair_and_keeps_the_reserved_forms_plain() {
        // The **first** `:` still decides, so every reserved/map form is `Plain`
        // — including `env:a::b`, whose key contains a `::` that a naive
        // `rfind`-first rewrite would mistake for a namespace separator.
        for plain in [
            "NAME",
            "env:X",
            "run:X",
            "MAP:key",
            "env:a::b",
            "GLYPH:a::b",
        ] {
            assert!(
                matches!(classify_ns(plain), NsForm::Plain),
                "expected Plain for `{plain}`",
            );
        }

        // A doubled first `:` splits the namespace off at the **last** `::`, at any
        // depth, and the surviving single `:` splits map from key.
        assert!(matches!(
            classify_ns("a::NAME"),
            NsForm::Const {
                ns: "a",
                bare: "NAME"
            }
        ));
        assert!(matches!(
            classify_ns("a::b::c::NAME"),
            NsForm::Const {
                ns: "a::b::c",
                bare: "NAME"
            }
        ));
        assert!(matches!(
            classify_ns("a::env:X"),
            NsForm::Map {
                ns: "a",
                map: "env",
                key: "X"
            }
        ));
        assert!(matches!(
            classify_ns("a::b::env:X"),
            NsForm::Map {
                ns: "a::b",
                map: "env",
                key: "X"
            }
        ));

        // The malformed set, which pins `is_ns_path` to a **per-segment `is_ident`**
        // rule rather than a non-empty one: under a non-empty-only predicate `a:::b`
        // (ns `a:`) and `a::b:c::d` (ns `a::b:c`) would classify as references into
        // namespaces no config can declare, and so would fault instead of surviving
        // literal.
        for bad in ["::x", "a:::b", "a::b:c::d", "a::b::", "a::b::1x"] {
            assert!(
                matches!(classify_ns(bad), NsForm::Malformed),
                "expected Malformed for `{bad}`",
            );
        }
    }

    #[test]
    fn as_ref_name_accepts_a_deep_bare_atom_and_still_rejects_a_broken_one() {
        assert_eq!(as_ref_name("@a::b::NAME"), Some("a::b::NAME"));
        assert_eq!(as_ref_name("@NAME"), Some("NAME"));
        // Every segment must be an identifier, and the atom must be whole: an empty
        // segment, a glued suffix, or a non-`@` word is a literal word, not a
        // reference.
        for bad in [
            "@",
            "@foo::",
            "@::X",
            "@a::b::",
            "@a::b::c/x",
            "git@github.com",
        ] {
            assert_eq!(as_ref_name(bad), None, "expected a literal for `{bad}`");
        }
    }

    // --- load_collecting co-reporting -----------------------------------------

    #[test]
    fn a_const_fault_and_a_semantic_fault_are_co_reported() {
        // A duplicate const AND a service with no trigger surface together, each
        // located at the (single) file.
        let o = collect("const A 1\nconst A 2\nservice s { run { run_cmd \"true\" } }");
        let dup = find(&o, |e| matches!(e, ConfigError::DuplicateConst { .. }));
        assert_eq!(dup.file, std::path::Path::new("afkd.conf"));
        let no_trigger = find(&o, |e| {
            matches!(e, ConfigError::ServiceWithoutTrigger { .. })
        });
        assert_eq!(no_trigger.file, std::path::Path::new("afkd.conf"));
    }
}
