//! The configuration **warning** type: a non-fatal note a config load may carry.
//!
//! Mirrors [`crate::error`], but for faults that do **not** stop a load: whichever
//! loading surface raised it — the first-fault
//! [`load`](crate::ConfigLoaderBuilder::load) or the accumulating
//! [`load_collecting`](crate::ConfigLoaderBuilder::load_collecting) — a warning rides
//! the `Ok` path, and the config still loads and validates. Each variant carries the
//! structured data a note is about, and the `Display` impl owns the **canonical
//! one-line message**, exactly as [`ConfigError`](crate::ConfigError) phrases a
//! fault once: presentation layers only print the `Display`, they never re-phrase
//! it. The variants are legal-but-a-footgun spellings — a policy that cannot mean
//! what it says, a definition that does nothing, a name the runtime will not find —
//! each documented on itself; see [`ConfigWarning`] for the current set.

use std::path::PathBuf;

/// A non-fatal note surfaced by a successful configuration load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWarning {
    /// An inner sandbox scope **widens** relative to the composed (meet) policy of
    /// its enclosing scopes: it asks for access the enclosing scopes do not grant,
    /// so the meet silently ignores or strips it (ADR-0011 §2, "composition can only
    /// restrict"). A footgun the author almost never intends — an inner
    /// `network host` under an outer `network none` is dead, and an inner fs grant
    /// disjoint from the outer collapses that path to *none* (an accidental lockout).
    /// A warning, never a fault: the config still loads and the run proceeds. The
    /// message names **both** scopes and the widening **axis** (see [`WideningAxis`]).
    SandboxWidening {
        /// The inner scope's sandbox name (the widening `in_sandbox`/service
        /// `sandbox` reference).
        inner: String,
        /// The nearest enclosing scope's sandbox name that binds the widened axis.
        outer: String,
        /// The axis on which the inner scope widens, carrying the compared modes.
        axis: WideningAxis,
        /// Line of the **inner** sandbox's definition (an `in_sandbox`/service
        /// `sandbox` reference carries no line of its own, so the referenced def's
        /// line locates the policy, as `reject_unknown_in_sandbox_refs` does).
        line: usize,
        /// The inner sandbox definition's source file, stamped through `include`s
        /// (like [`ConfigWarning::EmptyWorkflow`]'s `file`).
        file: PathBuf,
    },
    /// A `workflow` with zero steps: a harmless no-op (nothing runs when it is
    /// invoked). A nudge, not a fault — the config still loads and stays `✓ valid`
    /// . It carries the workflow's name and
    /// source line so the aligned card renders a usable `path:line`.
    EmptyWorkflow {
        /// Name of the empty workflow.
        name: String,
        /// Line of the `workflow` definition header.
        line: usize,
        /// The workflow definition's source file (the root config path, stamped by
        /// [`crate::validate`]).
        file: PathBuf,
    },
    /// A worker `model` value not in the provider's recognized-model set.
    /// Unlike an unknown `effort`/`permission_mode` (a hard [`crate::SettingsError`]),
    /// this is **non-fatal**: the value still forwards to `--model` verbatim (the
    /// runtime is the final judge of validity/access), so a brand-new model works
    /// before the list is updated — it just earns this nudge, optionally with a "did
    /// you mean …?" hint. Produced by the vendor crate, which knows the agent/model/line
    /// but not the source path, so its `file` is stamped at the wiring seam (as the
    /// config layer's own sandbox-`file` splice is), mirroring the other variants.
    UnknownModel {
        /// Name of the agent the unrecognized `model` was set on.
        agent: String,
        /// The unrecognized model value, verbatim (still forwarded to `--model`).
        model: String,
        /// Line the `model` setting appears on.
        line: usize,
        /// The nearest recognized model, when one is close enough to suggest (`None`
        /// when nothing plausibly matches — an honest "no guess").
        suggestion: Option<String>,
        /// The source file the setting was written in — **empty** as produced by the
        /// vendor crate, stamped with the root config path at the wiring seam that owns
        /// it ([`Self::with_source_file`]).
        file: PathBuf,
    },
    /// A `monthly` trigger's `day` list names a numeric day-of-month `> 28` (i.e.
    /// `29`/`30`/`31`), which does not occur in every month (ADR-0048 §overshoot). This
    /// is **non-fatal**: the value is accepted and the schedule simply fires only in
    /// months where the day exists (no clamp, no shift), so `day 31` runs seven months a
    /// year and silently skips the short ones. The nudge names the overshooting day(s),
    /// the service, and which months are skipped. `last` never overshoots, so it never
    /// produces this. Built by the app factory (which knows the service name via
    /// `ServiceCtx`) with an **empty** `file`, stamped with the root config path at the
    /// wiring seam (as [`ConfigWarning::UnknownModel`] is).
    MonthlyDayOvershoot {
        /// Name of the service whose `monthly` trigger overshoots.
        service: String,
        /// The overshooting numeric days (`> 28`), sorted ascending.
        days: Vec<u8>,
        /// Line the `day` setting appears on.
        line: usize,
        /// The source file the setting was written in — **empty** as produced by the
        /// app factory, stamped with the root config path at the wiring seam that owns
        /// it ([`Self::with_source_file`]).
        file: PathBuf,
    },
    /// A `monthly` trigger's `day` list names a **fifth** ordinal weekday (`fifth-mon`),
    /// which does not occur in every month (ADR-0054 — the `day 31` rule one step on).
    /// Non-fatal in exactly the same way: the token is accepted and the schedule fires
    /// only in the months where that fifth weekday exists (no clamp, no shift).
    ///
    /// A sibling of [`ConfigWarning::MonthlyDayOvershoot`] rather than a widening of it:
    /// which months a `fifth-mon` skips depends on the year, so its fix text can name no
    /// fixed month set the way `day 31`'s `Feb/Apr/Jun/Sep/Nov` does.
    /// `first`…`fourth-<wd>` always occur and `last-<wd>` always exists, so neither
    /// produces this. Built by the app factory with an **empty** `file`, stamped at the
    /// wiring seam (as [`ConfigWarning::MonthlyDayOvershoot`] is).
    MonthlyOrdinalOvershoot {
        /// Name of the service whose `monthly` trigger overshoots.
        service: String,
        /// The overshooting `fifth-<weekday>` tokens, canonically spelled.
        tokens: Vec<String>,
        /// Line the `day` setting appears on.
        line: usize,
        /// The source file the setting was written in — **empty** as produced by the
        /// app factory, stamped with the root config path at the wiring seam that owns
        /// it ([`Self::with_source_file`]).
        file: PathBuf,
    },
    /// A `webhook` trigger's `id` is short enough to be guessable (ADR-0055). The `id`
    /// **is** the secret (a capability URL — possession of the unguessable path is the
    /// authorization), so a short id is effectively an unauthenticated trigger anyone
    /// who guesses the path can fire. **Non-fatal**: the config still loads and the
    /// trigger works — afkd generates no id and does not force a length, it only nudges.
    /// Built by the app factory (which knows the service name via `ServiceCtx`) with an
    /// **empty** `file`, stamped with the root config path at the wiring seam (as
    /// [`ConfigWarning::MonthlyDayOvershoot`] is).
    WeakWebhookId {
        /// Name of the service whose `webhook` trigger has a weak id.
        service: String,
        /// The length (in characters) of the configured id.
        id_len: usize,
        /// Line the `id` setting appears on.
        line: usize,
        /// The source file the setting was written in — **empty** as produced by the
        /// app factory, stamped with the root config path at the wiring seam that owns
        /// it ([`Self::with_source_file`]).
        file: PathBuf,
    },
    /// A top-level `map` was named after a **reserved namespace** (`env` or `run`),
    /// which shadows that namespace for `@{env:key}`/`@{run:key}` lookups (ADR-0061 §5,
    /// ADR-0064): a key present in the map wins. Legal — reserving the word would be a
    /// second special case — but a footgun, so it warns. This is the **only** warning
    /// ADR-0061 defines; every other map/foreach fault is a hard error. Emitted
    /// statically off `raw.maps` by [`crate::validate`], reported against the `map` block
    /// line, so it surfaces on both the run and `validate` paths.
    MapNamedReserved {
        /// Which reserved namespace the map name shadows.
        namespace: ReservedNamespace,
        /// Line of the `map <namespace>` keyword.
        line: usize,
        /// The source file the `map` was written in, stamped through `include`s
        /// (like [`ConfigWarning::EmptyWorkflow`]'s `file`).
        file: PathBuf,
    },
    /// A `keys { … }` binding **stole** a key already bound to a different action —
    /// in an earlier block or the stock default (keybindings slice 1). The later
    /// binding wins the key, the earlier action loses it, and by construction the
    /// merged keymap holds no collision (last writer wins). **Non-fatal**: an override
    /// is exactly what a `keys` block is for, so it warns rather than faults — but a
    /// key silently changing action is worth a nudge naming both. Rebinding the *same*
    /// action to a new key steals nothing (no warning). Emitted by [`crate::keymap`],
    /// located at the winning binding's source file/line.
    KeySteal {
        /// The stolen key, in DSL spelling (`ctrl-c`, `enter`).
        key: String,
        /// The action that **lost** the key.
        loser: String,
        /// The action that **won** the key.
        winner: String,
        /// The scope the steal is in (`overview`, `output.tree`).
        scope: String,
        /// Line of the winning binding.
        line: usize,
        /// The source file the winning `keys` block was written in, stamped through
        /// `include`s (like [`ConfigWarning::MapNamedReserved`]'s `file`).
        file: PathBuf,
    },
    /// A `bind { … }` block opted **out** of its shared secret with a bare-word
    /// `password none` (ADR-0060 §6 amendment): the TCP endpoint binds
    /// unauthenticated, so anyone who can reach `listen` can attach and watch every
    /// run. **Non-fatal by design** — the opt-out is exactly what the sentinel is for,
    /// and afkd binds a `listen` as-is rather than second-guessing the operator's
    /// network — but it must never be silent, so it warns on every load. Address-blind:
    /// config-core parses no address (§5), so a non-loopback `listen` is named by the
    /// daemon's startup line, not here. Emitted statically off `raw.binds` by
    /// [`crate::validate`], reported against the `bind` block line.
    UnauthenticatedBind {
        /// Line of the `bind` keyword.
        line: usize,
        /// The source file the `bind` block was written in, stamped through `include`s
        /// (like [`ConfigWarning::MapNamedReserved`]'s `file`).
        file: PathBuf,
    },
    /// A top-level `sandbox` that does **not** name the per-run scratch dir in a
    /// `read_write` path (ADR-0011 §4.3). There is no auto-bind: an unnamed scratch dir
    /// is simply unreachable, so a step under this sandbox that writes its `run.log` /
    /// artifacts fails at run time. **Non-fatal** all the same — a tight sandbox around
    /// steps that never touch scratch is legitimate, and a `run_cmd` body is opaque
    /// shell, so afkd cannot know statically — it points at
    /// `read_write "@{env:AFKD_SCRATCH_DIR}"` instead of refusing the config. Emitted
    /// statically off `raw.sandboxes` by [`crate::validate`], reported against the
    /// `sandbox` block line.
    SandboxOmitsScratch {
        /// The sandbox's name (the `sandbox NAME { … }` header).
        sandbox: String,
        /// Line of the `sandbox` keyword.
        line: usize,
        /// The source file the `sandbox` block was written in, stamped through
        /// `include`s (like [`ConfigWarning::UnauthenticatedBind`]'s `file`).
        file: PathBuf,
    },
    /// A `skills` name the **compiled-in bundled skills do not carry** (ADR-0017 §5,
    /// ADR-0062 amendment). A name that resolves nowhere is silently dropped at run
    /// time — nothing is staged, the agent simply has no helper and improvises — so
    /// the static pass says what it can before the run.
    ///
    /// A **warning, never a fault**, and deliberately so: the static pass can prove a
    /// name **is** bundled (the embed is a compiled-in static, no I/O), but it cannot
    /// prove one is **absent** — a physical skills root
    /// (`<service root>/.afkd/skills`, `~/.afkd/skills`) on the machine that will run
    /// the config may legitimately supply it, and `validate` must never stat the live
    /// filesystem. Hard-erroring here would reject configs that are correct on their
    /// target host. `doctor` is the surface that *can* stat, and it fails hard.
    ///
    /// Produced by the wiring seam (which owns `include_dir!`, so it alone can ask the
    /// embed) with an **empty** `file`, stamped there like
    /// [`ConfigWarning::UnknownModel`]'s.
    UnbundledSkill {
        /// Name of the agent the skill was declared on — its definition for a
        /// [`SkillOrigin::Definition`], the called agent for a
        /// [`SkillOrigin::CallSite`].
        agent: String,
        /// The skill name, verbatim as written (a relative path: `trello` or
        /// `trello/commenting`).
        skill: String,
        /// Whether the name came from the agent's definition or from a call-site
        /// `run_agent … { worker { skills … } }` override — which decides both the
        /// wording and what `line` can honestly point at.
        origin: SkillOrigin,
        /// Line the declaration is located at: the `agent` header for a
        /// [`SkillOrigin::Definition`], the enclosing `service`/`workflow` header for
        /// a [`SkillOrigin::CallSite`] (no `Step` carries a line of its own).
        line: usize,
        /// The source file the declaration was written in — **empty** as produced by
        /// the wiring seam, stamped with the root config path there
        /// ([`Self::with_source_file`]).
        file: PathBuf,
    },
}

/// Where a [`ConfigWarning::UnbundledSkill`]'s name was written — the distinction
/// that keeps the message honest about the `line` it carries, since a `skills`
/// override can appear at a call site that has no source line of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillOrigin {
    /// An `agent NAME { worker … { skills … } }` definition: `line` is that agent's
    /// header line, exactly.
    Definition,
    /// A `run_agent NAME { worker { skills … } }` call-site override (ADR-0007 §5):
    /// `line` is the enclosing `service`/`workflow` header, so the message says the
    /// name came from an override and the reader knows to look inside that construct.
    CallSite,
}

/// A reserved `@{…}` namespace a top-level `map` can shadow (ADR-0061 §5,
/// ADR-0064). `Env` falls a missing key through to the real environment; `Run` is a
/// deferred run-facts namespace resolved by the vendor at run end — either shadow is
/// a footgun worth a nudge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservedNamespace {
    /// The `@{env:NAME}` environment namespace (ADR-0056).
    Env,
    /// The `@{run:KEY}` run-facts namespace (ADR-0064).
    Run,
}

/// The axis a [`ConfigWarning::SandboxWidening`] fired on, carrying the compared
/// modes so the message can name the specific widening (ADR-0011 §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WideningAxis {
    /// The `network` axis: the inner scope asks for a more privileged mode than the
    /// enclosing composed policy grants, so the meet's `min` keeps the outer value.
    Network {
        /// The inner scope's (wider) network mode.
        inner: WideningNetwork,
        /// The enclosing composed (stricter) network mode the meet keeps.
        outer: WideningNetwork,
    },
    /// The filesystem axis at a specific path: the inner scope grants access the
    /// enclosing composed policy does not.
    Fs {
        /// The path the inner scope grants.
        path: PathBuf,
        /// The inner scope's declared access at `path`.
        inner: WideningFs,
        /// The enclosing composed access at `path`: `Some(mode)` when an enclosing
        /// scope covers `path` with a **stricter** mode (the meet keeps `mode`), or
        /// `None` when **no** enclosing scope covers `path` at all (the meet drops it
        /// to none — the disjoint accidental-lockout case).
        outer: Option<WideningFs>,
    },
}

/// A network privilege mode, re-declared here (config sits *below* `afkd-sandbox`
/// in the crate DAG, so it cannot name that crate's `NetworkMode`). The privilege
/// order `None < Loopback < Host` mirrors it; only the widening analysis and this
/// message use it. The derived [`Ord`] **is** that privilege order (the meet is
/// `min`), so the variant declaration order below is load-bearing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WideningNetwork {
    /// No network (most restrictive).
    None,
    /// Isolated loopback only.
    Loopback,
    /// Full host network (most privileged).
    Host,
}

impl WideningNetwork {
    /// The `network` value token as written in the DSL (`none`/`loopback`/`host`).
    fn token(self) -> &'static str {
        match self {
            WideningNetwork::None => "none",
            WideningNetwork::Loopback => "loopback",
            WideningNetwork::Host => "host",
        }
    }
}

/// A filesystem access mode, re-declared here for the same DAG reason as
/// [`WideningNetwork`]. The privilege order is `ReadOnly < ReadWrite`; the derived
/// [`Ord`] is that order (variant declaration order is load-bearing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WideningFs {
    /// Visible but not writable (`read_only`).
    ReadOnly,
    /// Visible and writable (`read_write`).
    ReadWrite,
}

impl WideningFs {
    /// The short mode token used in the message (`ro`/`rw`).
    fn token(self) -> &'static str {
        match self {
            WideningFs::ReadOnly => "ro",
            WideningFs::ReadWrite => "rw",
        }
    }
}

impl ConfigWarning {
    /// The `<file>:<line>` locating this warning in its actual source file — pure
    /// data, the clickable location a rendering layer left-aligns into a column.
    pub fn location(&self) -> String {
        match self {
            ConfigWarning::SandboxWidening { file, line, .. }
            | ConfigWarning::EmptyWorkflow { file, line, .. }
            | ConfigWarning::UnknownModel { file, line, .. }
            | ConfigWarning::MonthlyDayOvershoot { file, line, .. }
            | ConfigWarning::MonthlyOrdinalOvershoot { file, line, .. }
            | ConfigWarning::WeakWebhookId { file, line, .. }
            | ConfigWarning::MapNamedReserved { file, line, .. }
            | ConfigWarning::KeySteal { file, line, .. }
            | ConfigWarning::UnauthenticatedBind { file, line, .. }
            | ConfigWarning::SandboxOmitsScratch { file, line, .. }
            | ConfigWarning::UnbundledSkill { file, line, .. } => {
                format!("{}:{line}", file.display())
            }
        }
    }

    /// Stamp `source` as this warning's [`Self::location`] file. A warning produced
    /// without knowing its source path (the vendor crate builds an
    /// [`ConfigWarning::UnknownModel`] with an empty `file`) is completed at the one
    /// wiring seam that owns the root config path — the same "file `None` at parse,
    /// filled at splice" pattern the config layer uses for sandbox scopes. Sets `file`
    /// on any variant, so the seam need not match on the variant.
    pub fn with_source_file(mut self, source: PathBuf) -> Self {
        match &mut self {
            ConfigWarning::SandboxWidening { file, .. }
            | ConfigWarning::EmptyWorkflow { file, .. }
            | ConfigWarning::UnknownModel { file, .. }
            | ConfigWarning::MonthlyDayOvershoot { file, .. }
            | ConfigWarning::MonthlyOrdinalOvershoot { file, .. }
            | ConfigWarning::WeakWebhookId { file, .. }
            | ConfigWarning::MapNamedReserved { file, .. }
            | ConfigWarning::KeySteal { file, .. }
            | ConfigWarning::UnauthenticatedBind { file, .. }
            | ConfigWarning::SandboxOmitsScratch { file, .. }
            | ConfigWarning::UnbundledSkill { file, .. } => *file = source,
        }
        self
    }

    /// The **located-free** worded body for the unified findings card (the mixed
    /// error+warning card the `validate` surface renders when errors are present).
    /// Phrased once here, so the renderer only measures/pads/prefixes. An empty
    /// workflow names itself; a widening carries its full sentence (it has no
    /// `→ fix`, so it reads as one long body).
    pub fn card_body(&self) -> String {
        match self {
            ConfigWarning::EmptyWorkflow { name, .. } => format!("empty workflow `{name}`"),
            ConfigWarning::SandboxWidening { .. } => self.widening_sentence(),
            ConfigWarning::UnknownModel { agent, model, .. } => format!(
                "unrecognized model `{model}` in agent `{agent}` — forwarded to the worker as-is"
            ),
            ConfigWarning::MonthlyDayOvershoot { service, days, .. } => {
                let joined = days
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("monthly day `{joined}` in `{service}` overshoots short months")
            }
            ConfigWarning::MonthlyOrdinalOvershoot {
                service, tokens, ..
            } => {
                let joined = tokens.join(" ");
                format!("monthly day `{joined}` in `{service}` overshoots short months")
            }
            ConfigWarning::WeakWebhookId {
                service, id_len, ..
            } => format!("webhook id in `{service}` is short ({id_len} chars) — a weak id is an unauthenticated trigger"),
            ConfigWarning::MapNamedReserved { namespace, .. } => match namespace {
                ReservedNamespace::Env => {
                    "map named `env` shadows the environment namespace".to_string()
                }
                ReservedNamespace::Run => {
                    "map named `run` shadows the run-facts namespace".to_string()
                }
            },
            ConfigWarning::KeySteal {
                key,
                loser,
                winner,
                scope,
                ..
            } => format!("key `{key}` rebound from `{loser}` to `{winner}` in `{scope}`"),
            ConfigWarning::UnauthenticatedBind { .. } => {
                "TCP bind opts out of its password with `password none` — the endpoint is \
                 unauthenticated"
                    .to_string()
            }
            ConfigWarning::SandboxOmitsScratch { sandbox, .. } => {
                format!("sandbox `{sandbox}` does not name the run scratch dir — writes to it will fail")
            }
            ConfigWarning::UnbundledSkill {
                agent,
                skill,
                origin,
                ..
            } => match origin {
                SkillOrigin::Definition => {
                    format!("skill `{skill}` in agent `{agent}` is not a bundled skill")
                }
                SkillOrigin::CallSite => format!(
                    "skill `{skill}` in a `run_agent {agent}` override is not a bundled skill"
                ),
            },
        }
    }

    /// The `→ fix` hint for the unified findings card. An empty workflow and a
    /// widening carry no one-line fix (the renderer then omits the `→` column for
    /// them).
    pub fn card_fix(&self) -> String {
        match self {
            ConfigWarning::EmptyWorkflow { .. } | ConfigWarning::SandboxWidening { .. } => {
                String::new()
            }
            ConfigWarning::UnknownModel { suggestion, .. } => match suggestion {
                Some(s) => format!("did you mean `{s}`?"),
                None => String::new(),
            },
            ConfigWarning::MonthlyDayOvershoot { days, .. } => {
                let max = days.iter().copied().max().unwrap_or(0);
                let months = skipped_months(days).join("/");
                format!("day {max} does not occur in {months}; those months are skipped")
            }
            // Month-independent by necessity: which months hold a fifth Monday depends on
            // the year, so — unlike the numeric variant — no fixed month set can be named.
            ConfigWarning::MonthlyOrdinalOvershoot { .. } => {
                "a fifth weekday does not occur in every month; those months are skipped"
                    .to_string()
            }
            ConfigWarning::WeakWebhookId { .. } => {
                "use a random id of at least 32 characters".to_string()
            }
            ConfigWarning::MapNamedReserved { namespace, .. } => match namespace {
                ReservedNamespace::Env => {
                    "a @{env:…} key falls through to the real environment; rename to avoid confusion"
                        .to_string()
                }
                ReservedNamespace::Run => {
                    "@{run:…} is reserved for run facts; rename to avoid confusion".to_string()
                }
            },
            ConfigWarning::KeySteal { .. } => {
                "both bind the key; the last block wins — drop or rebind one".to_string()
            }
            ConfigWarning::UnauthenticatedBind { .. } => {
                "anyone who can reach `listen` can attach; keep it on a trusted network \
                 (afkd speaks plaintext)"
                    .to_string()
            }
            ConfigWarning::SandboxOmitsScratch { .. } => {
                "add `read_write \"@{env:AFKD_SCRATCH_DIR}\"` to name it explicitly".to_string()
            }
            // A namespaced name is the near-miss worth spelling out: it reads like a
            // child of the skill named by its first segment, and it is not one — it is
            // a plain relative path a skills root must hold in full (ADR-0017 §5; the
            // `/`→`-` flatten is staging-only, ADR-0021).
            ConfigWarning::UnbundledSkill { skill, .. } => match namespace_head(skill) {
                Some(head) => format!(
                    "a namespaced name is a path under a skills root — \
                     `<root>/{skill}/SKILL.md` must exist; it is not part of the skill `{head}`"
                ),
                None => format!("a skills root must provide `<root>/{skill}/SKILL.md`"),
            },
        }
    }

    /// The location-free sentence a [`ConfigWarning::SandboxWidening`] renders (names
    /// both scopes and the widening axis). Empty for other variants. Split out so
    /// both [`Display`] (which prefixes the location) and [`Self::card_body`] (which
    /// aligns it into the mixed card) share the one wording.
    fn widening_sentence(&self) -> String {
        let ConfigWarning::SandboxWidening {
            inner, outer, axis, ..
        } = self
        else {
            return String::new();
        };
        match axis {
            WideningAxis::Network {
                inner: im,
                outer: om,
            } => format!(
                "sandbox `{inner}` widens network to `{}` inside `{outer}` (`{}`) — \
                 the meet keeps `{}`",
                im.token(),
                om.token(),
                om.token(),
            ),
            WideningAxis::Fs {
                path,
                inner: im,
                outer: Some(om),
            } => format!(
                "sandbox `{inner}` widens `{}` to `{}` inside `{outer}` (`{}`) — \
                 the meet keeps `{}`",
                path.display(),
                im.token(),
                om.token(),
                om.token(),
            ),
            WideningAxis::Fs {
                path, outer: None, ..
            } => format!(
                "sandbox `{inner}` grants `{}` not covered by `{outer}` — \
                 the meet drops it to none",
                path.display(),
            ),
        }
    }
}

/// The **first segment** of a namespaced skill name (`trello` of `trello/commenting`),
/// or `None` when the name is single-segment. Both separators count: the staging
/// flatten maps `/` and `\` alike (ADR-0021), so both spellings are namespaced.
fn namespace_head(skill: &str) -> Option<&str> {
    let head = skill.split(['/', '\\']).next().unwrap_or(skill);
    (head.len() < skill.len()).then_some(head)
}

/// The common-year (non-leap) month names shorter than the largest overshoot day —
/// the months a `monthly` `day` list's overshoot is skipped in (ADR-0048 §skipped). A
/// month lacks the configured day iff its length is `< max(days)`, so `max = 31`
/// yields `Feb/Apr/Jun/Sep/Nov` and `max ∈ {29, 30}` yields `Feb` alone. Feb is judged
/// on a non-leap basis — a `day 29` in a leap February does occur, but the nudge is
/// conservatively phrased "skipped in Feb"; the runtime schedule is exact regardless.
fn skipped_months(days: &[u8]) -> Vec<&'static str> {
    let max = days.iter().copied().max().unwrap_or(0);
    const MONTHS: [(&str, u8); 12] = [
        ("Jan", 31),
        ("Feb", 28),
        ("Mar", 31),
        ("Apr", 30),
        ("May", 31),
        ("Jun", 30),
        ("Jul", 31),
        ("Aug", 31),
        ("Sep", 30),
        ("Oct", 31),
        ("Nov", 30),
        ("Dec", 31),
    ];
    MONTHS
        .iter()
        .filter(|(_, len)| *len < max)
        .map(|(name, _)| *name)
        .collect()
}

impl std::fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The widening message names both scopes (`inner`, `outer`) and the
            // widening axis. The three shapes read, respectively:
            //   … sandbox `inner` widens network to `host` inside `outer` (`none`) — the meet keeps `none`
            //   … sandbox `inner` widens `/x` to `rw` inside `outer` (`ro`) — the meet keeps `ro`
            //   … sandbox `inner` grants `/x` not covered by `outer` — the meet drops it to none
            // The `⚠` glyph is the rendering layer's to prepend; the wording is here.
            ConfigWarning::SandboxWidening { .. } => {
                write!(f, "{}  {}", self.location(), self.widening_sentence())
            }
            // An empty workflow renders as `<file>:<line>  empty workflow `w``; it
            // carries no `→ fix` (nothing to change but the intent).
            ConfigWarning::EmptyWorkflow { .. } => {
                write!(f, "{}  {}", self.location(), self.card_body())
            }
            // An unrecognized model reads `<file>:<line>  unrecognized model `m` in
            // agent `a` — forwarded to the worker as-is  → did you mean `s`?`, dropping the
            // `  → …` tail when there is no near match (the same compose-from-pieces
            // wording the aligned card reuses via `card_body`/`card_fix`).
            ConfigWarning::UnknownModel { .. } => {
                let fix = self.card_fix();
                if fix.is_empty() {
                    write!(f, "{}  {}", self.location(), self.card_body())
                } else {
                    write!(f, "{}  {}  → {}", self.location(), self.card_body(), fix)
                }
            }
            // A monthly overshoot reads `<file>:<line>  monthly day `31` in `svc`
            // overshoots short months  → day 31 does not occur in Feb/Apr/Jun/Sep/Nov;
            // those months are skipped` — the body→fix shape,
            // composed from the same pieces the aligned card reuses via
            // `card_body`/`card_fix`, so the two surfaces stay in lockstep. The ordinal
            // sibling takes the same shape with a month-independent fix tail.
            ConfigWarning::MonthlyDayOvershoot { .. }
            | ConfigWarning::MonthlyOrdinalOvershoot { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
            // A weak webhook id reads `<file>:<line>  webhook id in `svc` is short (10
            // chars) — a weak id is an unauthenticated trigger  → use a random id of at
            // least 32 characters` — the same body→fix shape as the monthly overshoots.
            ConfigWarning::WeakWebhookId { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
            // A `map env`/`map run` shadow reads `<file>:<line>  map named `<ns>`
            // shadows the … namespace  → …; rename to avoid confusion` — the same
            // body→fix shape, with the namespace-specific wording from `card_body`/`card_fix`.
            ConfigWarning::MapNamedReserved { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
            // A key steal reads `<file>:<line>  key `x` rebound from `foo` to `bar` in
            // `overview`  → both bind the key; the last block wins — drop or rebind one`
            // — the same body→fix shape as the other single-line warnings.
            ConfigWarning::KeySteal { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
            // An open bind reads `<file>:<line>  TCP bind opts out of its password with
            // `password none` — the endpoint is unauthenticated  → anyone who can reach
            // `listen` can attach; …` — the same body→fix shape as the other single-line
            // warnings.
            ConfigWarning::UnauthenticatedBind { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
            // An unnamed-scratch nudge reads `<file>:<line>  sandbox `s` does not name
            // the run scratch dir — writes to it will fail  → add `read_write
            // "@{env:AFKD_SCRATCH_DIR}"` to name it explicitly` — the same body→fix shape
            // as the other single-line warnings.
            ConfigWarning::SandboxOmitsScratch { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
            // An unbundled skill reads `<file>:<line>  skill `trello/commenting` in agent
            // `bot` is not a bundled skill  → a namespaced name is a path under a skills
            // root — …` — the same body→fix shape as the other single-line warnings.
            ConfigWarning::UnbundledSkill { .. } => write!(
                f,
                "{}  {}  → {}",
                self.location(),
                self.card_body(),
                self.card_fix(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wording is an AC (the message names both scopes and the widening axis), so
    /// each of the three shapes is pinned verbatim. `location()` is the shared
    /// `<file>:<line>`.
    #[test]
    fn sandbox_widening_renders_each_shape() {
        // Network: an inner `host` under an outer `none`.
        let net = ConfigWarning::SandboxWidening {
            inner: "loose".to_string(),
            outer: "strict".to_string(),
            axis: WideningAxis::Network {
                inner: WideningNetwork::Host,
                outer: WideningNetwork::None,
            },
            line: 5,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            net.to_string(),
            "afkd.conf:5  sandbox `loose` widens network to `host` inside `strict` \
             (`none`) — the meet keeps `none`",
        );
        assert_eq!(net.location(), "afkd.conf:5");

        // Fs (stricter): inner `rw` over an outer that grants the same path `ro`.
        let fs_strict = ConfigWarning::SandboxWidening {
            inner: "loose".to_string(),
            outer: "strict".to_string(),
            axis: WideningAxis::Fs {
                path: PathBuf::from("/x"),
                inner: WideningFs::ReadWrite,
                outer: Some(WideningFs::ReadOnly),
            },
            line: 5,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            fs_strict.to_string(),
            "afkd.conf:5  sandbox `loose` widens `/x` to `rw` inside `strict` \
             (`ro`) — the meet keeps `ro`",
        );

        // Fs (disjoint): inner grants a path no enclosing scope covers.
        let fs_disjoint = ConfigWarning::SandboxWidening {
            inner: "loose".to_string(),
            outer: "strict".to_string(),
            axis: WideningAxis::Fs {
                path: PathBuf::from("/b"),
                inner: WideningFs::ReadWrite,
                outer: None,
            },
            line: 5,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            fs_disjoint.to_string(),
            "afkd.conf:5  sandbox `loose` grants `/b` not covered by `strict` \
             — the meet drops it to none",
        );
    }

    /// The wording is an AC: the message names the model + agent, says the value is
    /// **forwarded** (not dropped), and appends a `→ did you mean …?` only when a
    /// suggestion exists. `location()` is the shared `<file>:<line>`; the
    /// deprecation-only accessors stay empty for this variant.
    #[test]
    fn unknown_model_renders_with_and_without_a_suggestion() {
        let with_hint = ConfigWarning::UnknownModel {
            agent: "selfdev_critic".to_string(),
            model: "fable".to_string(),
            line: 45,
            suggestion: Some("claude-fable-5".to_string()),
            file: PathBuf::from("selfdev.conf"),
        };
        assert_eq!(with_hint.location(), "selfdev.conf:45");
        assert_eq!(
            with_hint.card_body(),
            "unrecognized model `fable` in agent `selfdev_critic` — forwarded to the worker as-is"
        );
        assert_eq!(with_hint.card_fix(), "did you mean `claude-fable-5`?");
        assert_eq!(
            with_hint.to_string(),
            "selfdev.conf:45  unrecognized model `fable` in agent `selfdev_critic` \
             — forwarded to the worker as-is  → did you mean `claude-fable-5`?",
        );
        // No near match ⇒ no `→ fix` (and the `Display` drops the ` → …` tail).
        let no_hint = ConfigWarning::UnknownModel {
            agent: "a".to_string(),
            model: "gpt-5".to_string(),
            line: 7,
            suggestion: None,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(no_hint.card_fix(), "");
        assert_eq!(
            no_hint.to_string(),
            "afkd.conf:7  unrecognized model `gpt-5` in agent `a` — forwarded to the worker as-is",
        );
    }

    /// The wording is an AC: the message names the overshooting day(s) + service, and
    /// the fix names the largest day and the months it is skipped in. `day 31` skips
    /// `Feb/Apr/Jun/Sep/Nov`; the shorter `day 30` skips only `Feb`. `location()` is the
    /// shared `<file>:<line>`; the deprecation-only accessors stay empty.
    #[test]
    fn monthly_day_overshoot_renders() {
        let w = ConfigWarning::MonthlyDayOvershoot {
            service: "month_end".to_string(),
            days: vec![29, 31],
            line: 12,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(w.location(), "afkd.conf:12");
        assert_eq!(
            w.card_body(),
            "monthly day `29 31` in `month_end` overshoots short months"
        );
        assert_eq!(
            w.card_fix(),
            "day 31 does not occur in Feb/Apr/Jun/Sep/Nov; those months are skipped"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:12  monthly day `29 31` in `month_end` overshoots short months  \
             → day 31 does not occur in Feb/Apr/Jun/Sep/Nov; those months are skipped",
        );

        // A `day 30` overshoot is only skipped in February.
        let d30 = ConfigWarning::MonthlyDayOvershoot {
            service: "svc".to_string(),
            days: vec![30],
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            d30.card_fix(),
            "day 30 does not occur in Feb; those months are skipped"
        );
    }

    /// The wording is an AC: the ordinal sibling takes the numeric variant's body shape,
    /// but its fix names **no** month set — which months hold a fifth Monday depends on
    /// the year. `location()` is the shared `<file>:<line>`; the deprecation-only
    /// accessors stay empty.
    #[test]
    fn monthly_ordinal_overshoot_renders() {
        let w = ConfigWarning::MonthlyOrdinalOvershoot {
            service: "sweep".to_string(),
            tokens: vec!["fifth-mon".to_string(), "fifth-fri".to_string()],
            line: 12,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(w.location(), "afkd.conf:12");
        assert_eq!(
            w.card_body(),
            "monthly day `fifth-mon fifth-fri` in `sweep` overshoots short months"
        );
        assert_eq!(
            w.card_fix(),
            "a fifth weekday does not occur in every month; those months are skipped"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:12  monthly day `fifth-mon fifth-fri` in `sweep` overshoots short \
             months  → a fifth weekday does not occur in every month; those months are skipped",
        );

        // A single token reads the same way — the fix text is month-independent, so it
        // does not vary with the token set the way `MonthlyDayOvershoot`'s does.
        let one = ConfigWarning::MonthlyOrdinalOvershoot {
            service: "svc".to_string(),
            tokens: vec!["fifth-sun".to_string()],
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            one.card_body(),
            "monthly day `fifth-sun` in `svc` overshoots short months"
        );
        assert_eq!(
            one.card_fix(),
            "a fifth weekday does not occur in every month; those months are skipped"
        );
    }

    /// The ordinal overshoot is produced by the app factory with an empty `file` too, and
    /// completes at the same `with_source_file` seam.
    #[test]
    fn monthly_ordinal_overshoot_stamps_the_source_file() {
        let unstamped = ConfigWarning::MonthlyOrdinalOvershoot {
            service: "svc".to_string(),
            tokens: vec!["fifth-mon".to_string()],
            line: 9,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":9");
        let stamped = unstamped.with_source_file(PathBuf::from("afkd.conf"));
        assert_eq!(stamped.location(), "afkd.conf:9");
    }

    /// A monthly overshoot is produced by the app factory with an empty `file`, stamped
    /// at the wiring seam via `with_source_file` (like `UnknownModel`).
    #[test]
    fn monthly_day_overshoot_stamps_the_source_file() {
        let unstamped = ConfigWarning::MonthlyDayOvershoot {
            service: "svc".to_string(),
            days: vec![31],
            line: 9,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":9");
        let stamped = unstamped.with_source_file(PathBuf::from("afkd.conf"));
        assert_eq!(stamped.location(), "afkd.conf:9");
    }

    /// The weak-webhook-id nudge (ADR-0055) names the service + the id length, and its
    /// fix names the 32-char floor. `location()` is the shared `<file>:<line>`; the
    /// deprecation-only accessors stay empty.
    #[test]
    fn weak_webhook_id_renders() {
        let w = ConfigWarning::WeakWebhookId {
            service: "deploy".to_string(),
            id_len: 10,
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(w.location(), "afkd.conf:4");
        assert_eq!(
            w.card_body(),
            "webhook id in `deploy` is short (10 chars) — a weak id is an unauthenticated trigger"
        );
        assert_eq!(w.card_fix(), "use a random id of at least 32 characters");
        assert_eq!(
            w.to_string(),
            "afkd.conf:4  webhook id in `deploy` is short (10 chars) — a weak id is an \
             unauthenticated trigger  → use a random id of at least 32 characters",
        );
    }

    /// The weak-id nudge is produced by the app factory with an empty `file`, stamped at
    /// the wiring seam via `with_source_file` (like the monthly overshoots).
    #[test]
    fn weak_webhook_id_stamps_the_source_file() {
        let unstamped = ConfigWarning::WeakWebhookId {
            service: "deploy".to_string(),
            id_len: 10,
            line: 9,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":9");
        let stamped = unstamped.with_source_file(PathBuf::from("afkd.conf"));
        assert_eq!(stamped.location(), "afkd.conf:9");
    }

    /// The `map env` shadow warning (ADR-0061 §5) names the shadow and points at the
    /// `@{env:…}` fall-through in its fix. `location()` is the shared `<file>:<line>`;
    /// the deprecation-only accessors stay empty.
    #[test]
    fn map_named_env_renders() {
        let w = ConfigWarning::MapNamedReserved {
            namespace: ReservedNamespace::Env,
            line: 1,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(w.location(), "afkd.conf:1");
        assert_eq!(
            w.card_body(),
            "map named `env` shadows the environment namespace"
        );
        assert_eq!(
            w.card_fix(),
            "a @{env:…} key falls through to the real environment; rename to avoid confusion"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:1  map named `env` shadows the environment namespace  → \
             a @{env:…} key falls through to the real environment; rename to avoid confusion",
        );
    }

    /// The `map run` shadow warning (ADR-0064) shares the shape but names the
    /// run-facts namespace instead — one rule (the same variant), two namespaces.
    #[test]
    fn map_named_run_renders() {
        let w = ConfigWarning::MapNamedReserved {
            namespace: ReservedNamespace::Run,
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(w.location(), "afkd.conf:4");
        assert_eq!(
            w.card_body(),
            "map named `run` shadows the run-facts namespace"
        );
        assert_eq!(
            w.card_fix(),
            "@{run:…} is reserved for run facts; rename to avoid confusion"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:4  map named `run` shadows the run-facts namespace  → \
             @{run:…} is reserved for run facts; rename to avoid confusion",
        );
    }

    /// The key-steal warning (keybindings slice 1) names the key + both actions in its
    /// body, and its fix says the last block wins. Pins `card_body()`/`card_fix()` (the
    /// mixed-findings-card surface) **and** the `Display` (`✓`-path) render, mirroring
    /// the `MapNamedReserved` tests.
    #[test]
    fn key_steal_renders() {
        let w = ConfigWarning::KeySteal {
            key: "x".to_string(),
            loser: "service_stop".to_string(),
            winner: "service_start".to_string(),
            scope: "overview".to_string(),
            line: 3,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(w.location(), "afkd.conf:3");
        assert_eq!(
            w.card_body(),
            "key `x` rebound from `service_stop` to `service_start` in `overview`"
        );
        assert_eq!(
            w.card_fix(),
            "both bind the key; the last block wins — drop or rebind one"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:3  key `x` rebound from `service_stop` to `service_start` in `overview`  \
             → both bind the key; the last block wins — drop or rebind one",
        );
    }

    /// The open-endpoint warning (ADR-0060 §6 amendment) names the sentinel in its body
    /// and the blast radius in its fix — including that afkd speaks plaintext, so the
    /// reader is not left thinking the transport protects what the password no longer
    /// does. Pins `card_body()`/`card_fix()` and the `Display` render, and re-stamps the
    /// file, mirroring the `KeySteal` pair.
    #[test]
    fn unauthenticated_bind_renders() {
        let w = ConfigWarning::UnauthenticatedBind {
            line: 12,
            file: PathBuf::from("/home/u/.afkd/afkd.conf"),
        };
        assert_eq!(w.location(), "/home/u/.afkd/afkd.conf:12");
        assert_eq!(
            w.card_body(),
            "TCP bind opts out of its password with `password none` — the endpoint is \
             unauthenticated"
        );
        assert_eq!(
            w.card_fix(),
            "anyone who can reach `listen` can attach; keep it on a trusted network \
             (afkd speaks plaintext)"
        );
        assert_eq!(
            w.to_string(),
            "/home/u/.afkd/afkd.conf:12  TCP bind opts out of its password with `password none` \
             — the endpoint is unauthenticated  → anyone who can reach `listen` can attach; \
             keep it on a trusted network (afkd speaks plaintext)",
        );
        let restamped = w.with_source_file(PathBuf::from("other.conf"));
        assert_eq!(restamped.location(), "other.conf:12");
    }

    /// The unnamed-scratch nudge (ADR-0011 §4.3) names the sandbox in its body and the
    /// explicit-naming fix in its `→` tail. Pins `location()`/`card_body()`/`card_fix()`
    /// and the `Display` render, and re-stamps the file, mirroring the
    /// `unauthenticated_bind` pair.
    #[test]
    fn sandbox_omits_scratch_renders() {
        let w = ConfigWarning::SandboxOmitsScratch {
            sandbox: "repo-only".to_string(),
            line: 7,
            file: PathBuf::from("/home/u/.afkd/afkd.conf"),
        };
        assert_eq!(w.location(), "/home/u/.afkd/afkd.conf:7");
        assert_eq!(
            w.card_body(),
            "sandbox `repo-only` does not name the run scratch dir — writes to it will fail"
        );
        assert_eq!(
            w.card_fix(),
            "add `read_write \"@{env:AFKD_SCRATCH_DIR}\"` to name it explicitly"
        );
        assert_eq!(
            w.to_string(),
            "/home/u/.afkd/afkd.conf:7  sandbox `repo-only` does not name the run scratch dir \
             — writes to it will fail  → add `read_write \"@{env:AFKD_SCRATCH_DIR}\"` to name \
             it explicitly",
        );
        let restamped = w.with_source_file(PathBuf::from("other.conf"));
        assert_eq!(restamped.location(), "other.conf:7");
    }

    /// The key-steal warning stamps its own source file at emit time (unlike the
    /// vendor-built warnings), so `with_source_file` re-stamps it just as uniformly.
    #[test]
    fn key_steal_stamps_the_source_file() {
        let unstamped = ConfigWarning::KeySteal {
            key: "x".to_string(),
            loser: "a".to_string(),
            winner: "b".to_string(),
            scope: "overview".to_string(),
            line: 9,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":9");
        let stamped = unstamped.with_source_file(PathBuf::from("afkd.conf"));
        assert_eq!(stamped.location(), "afkd.conf:9");
    }

    /// A warning produced without a source path (the vendor crate builds `UnknownModel`
    /// with an empty `file`) is completed at the wiring seam via `with_source_file`,
    /// which the `location()` then renders as a usable `path:line`.
    #[test]
    fn with_source_file_stamps_the_location() {
        let unstamped = ConfigWarning::UnknownModel {
            agent: "a".to_string(),
            model: "fable".to_string(),
            line: 45,
            suggestion: Some("claude-fable-5".to_string()),
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":45");
        let stamped = unstamped.with_source_file(PathBuf::from("selfdev.conf"));
        assert_eq!(stamped.location(), "selfdev.conf:45");
    }

    /// The unbundled-skill nudge over the **live** typo (`trello/commenting`, a
    /// namespaced near-miss of the bundled `trello`): the body names the skill and the
    /// agent it was declared on, and the `→` tail records what a namespaced name
    /// actually means — a path under a skills root, not a child of `trello`. Produced
    /// with an empty `file` and stamped at the wiring seam, like `UnknownModel`.
    #[test]
    fn unbundled_skill_renders_a_namespaced_definition() {
        let unstamped = ConfigWarning::UnbundledSkill {
            agent: "afkd::discuss".to_string(),
            skill: "trello/commenting".to_string(),
            origin: SkillOrigin::Definition,
            line: 31,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":31");
        let w = unstamped.with_source_file(PathBuf::from("/home/u/.afkd/selfdev.conf"));
        assert_eq!(w.location(), "/home/u/.afkd/selfdev.conf:31");
        assert_eq!(
            w.card_body(),
            "skill `trello/commenting` in agent `afkd::discuss` is not a bundled skill"
        );
        assert_eq!(
            w.card_fix(),
            "a namespaced name is a path under a skills root — \
             `<root>/trello/commenting/SKILL.md` must exist; it is not part of the skill `trello`"
        );
        assert_eq!(
            w.to_string(),
            "/home/u/.afkd/selfdev.conf:31  skill `trello/commenting` in agent `afkd::discuss` \
             is not a bundled skill  → a namespaced name is a path under a skills root — \
             `<root>/trello/commenting/SKILL.md` must exist; it is not part of the skill `trello`",
        );
    }

    /// A **single-segment** name has no namespace to explain, so the fix is the bare
    /// `<root>/<name>/SKILL.md` shape. Driven over a unicode name, to pin that the
    /// wording is byte-blind (the name is interpolated verbatim, never truncated).
    #[test]
    fn unbundled_skill_renders_a_single_segment_definition() {
        let w = ConfigWarning::UnbundledSkill {
            agent: "編集者".to_string(),
            skill: "校閲".to_string(),
            origin: SkillOrigin::Definition,
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            w.card_body(),
            "skill `校閲` in agent `編集者` is not a bundled skill"
        );
        assert_eq!(
            w.card_fix(),
            "a skills root must provide `<root>/校閲/SKILL.md`"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:4  skill `校閲` in agent `編集者` is not a bundled skill  → \
             a skills root must provide `<root>/校閲/SKILL.md`",
        );
    }

    /// A **call-site** override says so in its body — its `line` is the enclosing
    /// `service`/`workflow` header, not the `run_agent` step (no `Step` carries a
    /// line), so the wording has to point the reader inside that construct. Driven
    /// over a backslash-namespaced, long name: both separators are namespaces (the
    /// staging flatten maps them alike), and nothing is elided.
    #[test]
    fn unbundled_skill_renders_a_call_site_override() {
        let skill = "engineering\\review/deeply/nested/pull-request-commentary".to_string();
        let w = ConfigWarning::UnbundledSkill {
            agent: "reviewer".to_string(),
            skill: skill.clone(),
            origin: SkillOrigin::CallSite,
            line: 118,
            file: PathBuf::from("services/review.conf"),
        };
        assert_eq!(
            w.card_body(),
            format!("skill `{skill}` in a `run_agent reviewer` override is not a bundled skill")
        );
        assert_eq!(
            w.card_fix(),
            format!(
                "a namespaced name is a path under a skills root — `<root>/{skill}/SKILL.md` \
                 must exist; it is not part of the skill `engineering`"
            )
        );
        assert!(w.to_string().starts_with("services/review.conf:118  "));
    }

    /// The namespace split is on the **first** separator of either spelling, and an
    /// empty name (an edge the walk can hand it) is single-segment, never a panic.
    #[test]
    fn namespace_head_splits_on_the_first_separator_of_either_spelling() {
        assert_eq!(namespace_head("trello/commenting"), Some("trello"));
        assert_eq!(namespace_head("a\\b"), Some("a"));
        assert_eq!(namespace_head("a/b/c"), Some("a"));
        assert_eq!(namespace_head("trello"), None);
        assert_eq!(namespace_head(""), None);
        // A leading separator makes the head empty — still namespaced, still no panic.
        assert_eq!(namespace_head("/x"), Some(""));
    }
}
