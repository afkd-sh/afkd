//! The configuration **warning** type: a non-fatal note a config load may carry.
//!
//! Mirrors [`crate::error`], but for faults that do **not** stop a load: a warning
//! rides beside the lowered config, which still loads. Each variant carries the
//! structured data a note is about, and words itself in two cells —
//! [`ConfigWarning::card_body`] (what is wrong) and [`ConfigWarning::card_fix`] (what to
//! type), the split ADR-0074 fixes for the whole `validate` surface — which the
//! `Display` impl composes into the **canonical one-line message**, exactly as
//! [`ConfigError`](crate::ConfigError) phrases a fault once: presentation layers only
//! print those, they never re-phrase. The variants are legal-but-a-footgun spellings —
//! a policy that cannot mean what it says, a definition that does nothing, a name the
//! runtime will not find — each documented on itself; see [`ConfigWarning`] for the
//! current set.

use std::path::PathBuf;

/// A non-fatal note surfaced by a successful configuration load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWarning {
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
    /// is **non-fatal**: the value is accepted and the schedule simply runs only in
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
    /// Non-fatal in exactly the same way: the token is accepted and the schedule runs
    /// only in the months where that fifth weekday exists (no clamp, no shift).
    ///
    /// A sibling of [`ConfigWarning::MonthlyDayOvershoot`] rather than a widening of it:
    /// which months a `fifth-mon` skips depends on the year, so its body names the
    /// *weekday* rather than the fixed `Feb/Apr/Jun/Sep/Nov` set `day 31` can name.
    /// `first`…`fourth-<wd>` always occur and `last-<wd>` always exists, so neither
    /// produces this — which is exactly what the fix names (`day last-mon`). Built by the
    /// app factory with an **empty** `file`, stamped at the wiring seam (as
    /// [`ConfigWarning::MonthlyDayOvershoot`] is).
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
    /// A service declares `instances auto` behind a trigger that **claims no work**
    /// (ADR-0047's `auto` amendment). Only a claim-bearing trigger — the forge/board
    /// pollers, which take the next unclaimed unit off a shared queue — gains throughput
    /// from a second copy; on an `interval`, `daily`, `hourly`, `monthly`, `fswatch`,
    /// `webhook` or `manual` trigger, a minted copy runs its **own** schedule, so the pool
    /// adds runs rather than capacity.
    ///
    /// **Non-fatal**: the mechanism is well-defined either way — the pool still grows
    /// while every copy is busy and retires copies on their cool-down — so this is a
    /// footgun, not a fault, and the config loads and runs. Built at the app's wiring
    /// seam (which knows the built trigger's claim bit) with an **empty** `file`,
    /// stamped with the root config path there (as [`ConfigWarning::MonthlyDayOvershoot`]
    /// is).
    AutoInstancesWithoutClaims {
        /// Name of the service declaring `instances auto`.
        service: String,
        /// The trigger kind as written (`interval`, `webhook`, …).
        kind: String,
        /// Line of the service's authored block header — `Service` carries no
        /// `instances` line, and the block header is what the operator edits.
        line: usize,
        /// The source file the service was written in — **empty** as produced by the
        /// wiring seam, stamped with the root config path there
        /// ([`Self::with_source_file`]).
        file: PathBuf,
    },
    /// A `webhook` trigger's `id` is short enough to be guessable (ADR-0055). The `id`
    /// **is** the secret (a capability URL — possession of the unguessable path is the
    /// authorization), so a short id is effectively an unauthenticated trigger anyone
    /// who guesses the path can run. **Non-fatal**: the config still loads and the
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
        /// The source file the winning `keys` block was written in.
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
    /// (`<service root>/.afkd/skills`, `~/.config/afkd/skills`) on the machine that will run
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
        /// The skill name, verbatim as written (a relative path: `kanban` or
        /// `kanban/commenting`).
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
    /// A warning the config language v2 pipeline (`afkd_lang`, ADR-0083) reports: an
    /// unimported package, an unresolved skill, a weak secret (lang-v2 §18.3). Carried
    /// already rendered, like [`ConfigError::Lang`](crate::ConfigError::Lang), and
    /// displayed as its §18.1 headline.
    Lang {
        /// The file the warning is about, as read.
        file: PathBuf,
        /// The line it starts on.
        line: usize,
        /// The message alone, without location or severity.
        message: String,
        /// The §18.1 text form.
        rendered: String,
        /// The §18.1 JSON form, one compact object.
        json: String,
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

impl ConfigWarning {
    /// The `<file>:<line>` locating this warning in its actual source file — pure
    /// data, the clickable location a rendering layer left-aligns into a column.
    pub fn location(&self) -> String {
        match self {
            ConfigWarning::UnknownModel { file, line, .. }
            | ConfigWarning::MonthlyDayOvershoot { file, line, .. }
            | ConfigWarning::MonthlyOrdinalOvershoot { file, line, .. }
            | ConfigWarning::AutoInstancesWithoutClaims { file, line, .. }
            | ConfigWarning::WeakWebhookId { file, line, .. }
            | ConfigWarning::KeySteal { file, line, .. }
            | ConfigWarning::UnbundledSkill { file, line, .. }
            | ConfigWarning::Lang { file, line, .. } => {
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
            ConfigWarning::UnknownModel { file, .. }
            | ConfigWarning::MonthlyDayOvershoot { file, .. }
            | ConfigWarning::MonthlyOrdinalOvershoot { file, .. }
            | ConfigWarning::AutoInstancesWithoutClaims { file, .. }
            | ConfigWarning::WeakWebhookId { file, .. }
            | ConfigWarning::KeySteal { file, .. }
            | ConfigWarning::UnbundledSkill { file, .. } => *file = source,
            // A v2 warning is located by the program that raised it, never stamped.
            ConfigWarning::Lang { .. } => {}
        }
        self
    }

    /// The **located-free** worded body for the unified findings card — the aligned
    /// card the `validate` surface renders on **both** paths (with errors and without).
    /// Phrased once here, so the renderer only measures/pads/prefixes.
    ///
    /// The body states the **fault**, its consequence included; what to type lives in
    /// [`Self::card_fix`] (ADR-0074). Sentence case, unless the first token is something
    /// the reader wrote or must type verbatim, which stands exactly as written.
    pub fn card_body(&self) -> String {
        match self {
            ConfigWarning::UnknownModel { agent, model, .. } => format!(
                "Unrecognized model `{model}` in agent `{agent}` — forwarded to the worker \
                 as written"
            ),
            ConfigWarning::MonthlyDayOvershoot { service, days, .. } => {
                let joined = days
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                let months = skipped_months(days).join("/");
                format!(
                    "Monthly `day {joined}` in `{service}` never runs in {months} — \
                     those months are shorter"
                )
            }
            ConfigWarning::MonthlyOrdinalOvershoot {
                service, tokens, ..
            } => {
                let joined = tokens.join(" ");
                let weekdays = fifth_weekday_names(tokens).join("/");
                format!(
                    "Monthly `day {joined}` in `{service}` never runs in a month with no \
                     fifth {weekdays}"
                )
            }
            ConfigWarning::AutoInstancesWithoutClaims { service, kind, .. } => format!(
                "Service `{service}` grows an `instances auto` pool behind a `{kind}` \
                 trigger — a minted copy runs its own schedule, adding runs, not capacity"
            ),
            ConfigWarning::WeakWebhookId {
                service, id_len, ..
            } => format!(
                "Webhook id in `{service}` is {id_len} characters — the id is the only \
                 credential the trigger has"
            ),
            ConfigWarning::KeySteal {
                key,
                loser,
                winner,
                scope,
                ..
            } => format!(
                "Key `{key}` moves from `{loser}` to `{winner}` in `{scope}` — \
                 the last binding wins"
            ),
            // A namespaced name is the near-miss worth spelling out, and it belongs in the
            // body: it reads like a child of the skill named by its first segment, and it
            // is not one — it is a plain relative path a skills root must hold in full
            // (ADR-0017 §5; the `/`→`-` flatten is staging-only, ADR-0021).
            ConfigWarning::UnbundledSkill {
                agent,
                skill,
                origin,
                ..
            } => {
                let prefix = match origin {
                    SkillOrigin::Definition => {
                        format!("Skill `{skill}` in agent `{agent}` is not bundled")
                    }
                    SkillOrigin::CallSite => {
                        format!("Skill `{skill}` in a `run_agent {agent}` override is not bundled")
                    }
                };
                match namespace_head(skill) {
                    Some(head) => format!(
                        "{prefix} — a namespaced name is a path under a skills root, not part \
                         of the skill `{head}`"
                    ),
                    None => format!("{prefix} — nothing is staged and the agent improvises"),
                }
            }
            // v2's own wording (§18.1), which a card shows as the rendered block.
            ConfigWarning::Lang { message, .. } => message.clone(),
        }
    }

    /// The `→ fix` hint for the unified findings card: **what to type**, in the
    /// imperative (ADR-0074). Empty only for an [`ConfigWarning::UnknownModel`] with no
    /// near match — an honest "no guess" — and the renderer then omits the `→` column.
    pub fn card_fix(&self) -> String {
        match self {
            ConfigWarning::UnknownModel { suggestion, .. } => match suggestion {
                Some(s) => format!("Did you mean `{s}`?"),
                None => String::new(),
            },
            // `last` is the one numeric spelling that never overshoots (ADR-0048), so the
            // fix names what to write instead of only what the schedule loses.
            ConfigWarning::MonthlyDayOvershoot { .. } => {
                "Use `day last` to run on the final day of every month".to_string()
            }
            // `last-<wd>` is the ordinal sibling of `day last`: every month has one
            // (ADR-0054), so each overshooting token maps to its own always-present twin.
            ConfigWarning::MonthlyOrdinalOvershoot { tokens, .. } => {
                let joined = last_tokens(tokens).join(" ");
                format!("Use `day {joined}` to run in every month")
            }
            // The pool is only ever useful behind a claim-bearing trigger, so the fix
            // is the count the operator meant: one copy, or a fixed N of them.
            ConfigWarning::AutoInstancesWithoutClaims { .. } => {
                "Drop `instances auto`, or set a fixed count".to_string()
            }
            ConfigWarning::WeakWebhookId { .. } => {
                "Use a random id of at least 32 characters".to_string()
            }
            ConfigWarning::KeySteal { .. } => "Drop one binding, or rebind one action".to_string(),
            ConfigWarning::UnbundledSkill { skill, .. } => {
                format!("Provide `<root>/{skill}/SKILL.md`, or use a bundled name")
            }
            // The hints ride inside the rendered block.
            ConfigWarning::Lang { .. } => String::new(),
        }
    }
}

/// The **first segment** of a namespaced skill name (`kanban` of `kanban/commenting`),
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

/// The long weekday names a `fifth-<wd>` token set overshoots on, in token order
/// (`fifth-mon fifth-fri` ⇒ `Monday`, `Friday`). Which months hold a fifth Monday
/// depends on the year (ADR-0054), so the body names the *weekday* rather than a fixed
/// month set the way [`skipped_months`] does for `day 31`. A token whose suffix is not
/// a known weekday keeps its own spelling — the wording never invents a name.
fn fifth_weekday_names(tokens: &[String]) -> Vec<String> {
    const WEEKDAY_NAMES: [(&str, &str); 7] = [
        ("mon", "Monday"),
        ("tue", "Tuesday"),
        ("wed", "Wednesday"),
        ("thu", "Thursday"),
        ("fri", "Friday"),
        ("sat", "Saturday"),
        ("sun", "Sunday"),
    ];
    tokens
        .iter()
        .map(|token| {
            let suffix = token.rsplit('-').next().unwrap_or(token);
            WEEKDAY_NAMES
                .iter()
                .find(|(short, _)| *short == suffix)
                .map(|(_, long)| (*long).to_string())
                .unwrap_or_else(|| token.clone())
        })
        .collect()
}

/// The always-present twin of each overshooting ordinal token: `fifth-mon` ⇒
/// `last-mon` (ADR-0054 — every month has a last Monday), so the fix can name the
/// tokens to type in place of the ones that overshoot. A token with no `fifth-` prefix
/// is passed through untouched.
fn last_tokens(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .map(|token| match token.strip_prefix("fifth-") {
            Some(weekday) => format!("last-{weekday}"),
            None => token.clone(),
        })
        .collect()
}

impl std::fmt::Display for ConfigWarning {
    /// The `  → …` tail is elided when the fix is empty (an
    /// [`ConfigWarning::UnknownModel`] with no near match). The `⚠` glyph is the
    /// rendering layer's to prepend; the wording is here.
    ///
    /// A [`ConfigWarning::Lang`] is the exception: it displays as its §18.1 headline,
    /// `file:line:col: warning: message`, v2's one wording.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let ConfigWarning::Lang { rendered, .. } = self {
            return f.write_str(crate::error::headline(rendered));
        }
        let fix = self.card_fix();
        if fix.is_empty() {
            write!(f, "{}  {}", self.location(), self.card_body())
        } else {
            write!(f, "{}  {}  → {fix}", self.location(), self.card_body())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::report::assert_card_prose;

    /// The wording is an AC: the message names the model + agent, says the value is
    /// **forwarded** (not dropped), and appends a `→ Did you mean …?` only when a
    /// suggestion exists. `location()` is the shared `<file>:<line>`; a suggestion-less
    /// nudge is the one warning that renders no `→` column at all.
    #[test]
    fn unknown_model_renders_with_and_without_a_suggestion() {
        let with_hint = ConfigWarning::UnknownModel {
            agent: "selfdev_critic".to_string(),
            model: "opus-4-8".to_string(),
            line: 45,
            suggestion: Some("claude-opus-4-8".to_string()),
            file: PathBuf::from("selfdev.conf"),
        };
        assert_eq!(with_hint.location(), "selfdev.conf:45");
        assert_eq!(
            with_hint.card_body(),
            "Unrecognized model `opus-4-8` in agent `selfdev_critic` — forwarded to the worker \
             as written"
        );
        assert_eq!(with_hint.card_fix(), "Did you mean `claude-opus-4-8`?");
        assert_eq!(
            with_hint.to_string(),
            "selfdev.conf:45  Unrecognized model `opus-4-8` in agent `selfdev_critic` \
             — forwarded to the worker as written  → Did you mean `claude-opus-4-8`?",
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
            "afkd.conf:7  Unrecognized model `gpt-5` in agent `a` — forwarded to the worker \
             as written",
        );
    }

    /// The wording is an AC: the body names the overshooting day(s), the service, and the
    /// months that are too short; the fix names `day last` — the one numeric spelling that
    /// runs in every month (ADR-0048). `day 31` skips `Feb/Apr/Jun/Sep/Nov`; the shorter
    /// `day 30` skips only `Feb`, and both take the same fix.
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
            "Monthly `day 29 31` in `month_end` never runs in Feb/Apr/Jun/Sep/Nov — \
             those months are shorter"
        );
        assert_eq!(
            w.card_fix(),
            "Use `day last` to run on the final day of every month"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:12  Monthly `day 29 31` in `month_end` never runs in \
             Feb/Apr/Jun/Sep/Nov — those months are shorter  → Use `day last` to run on \
             the final day of every month",
        );

        // A `day 30` overshoot is only short of February.
        let d30 = ConfigWarning::MonthlyDayOvershoot {
            service: "svc".to_string(),
            days: vec![30],
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            d30.card_body(),
            "Monthly `day 30` in `svc` never runs in Feb — those months are shorter"
        );
        assert_eq!(
            d30.card_fix(),
            "Use `day last` to run on the final day of every month"
        );
    }

    /// The wording is an AC: the ordinal sibling names **no** month set — which months
    /// hold a fifth Monday depends on the year — so its body names the weekday(s)
    /// instead, and its fix maps each `fifth-<wd>` to the `last-<wd>` every month has
    /// (ADR-0054). Both the multi- and single-token shapes are pinned, since each
    /// interpolates the whole token list.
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
            "Monthly `day fifth-mon fifth-fri` in `sweep` never runs in a month with no \
             fifth Monday/Friday"
        );
        assert_eq!(
            w.card_fix(),
            "Use `day last-mon last-fri` to run in every month"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:12  Monthly `day fifth-mon fifth-fri` in `sweep` never runs in a \
             month with no fifth Monday/Friday  → Use `day last-mon last-fri` to run in \
             every month",
        );

        // A single token names its own weekday and its own `last-` twin.
        let one = ConfigWarning::MonthlyOrdinalOvershoot {
            service: "svc".to_string(),
            tokens: vec!["fifth-sun".to_string()],
            line: 4,
            file: PathBuf::from("afkd.conf"),
        };
        assert_eq!(
            one.card_body(),
            "Monthly `day fifth-sun` in `svc` never runs in a month with no fifth Sunday"
        );
        assert_eq!(one.card_fix(), "Use `day last-sun` to run in every month");
    }

    /// The two ordinal-token helpers are total: every canonical weekday suffix maps to
    /// its long name and its `last-` twin, and an unrecognized token (an edge the walk
    /// can hand them) passes through verbatim rather than being invented or dropped.
    #[test]
    fn ordinal_token_helpers_map_every_weekday_and_pass_the_unknown_through() {
        let tokens: Vec<String> = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
            .iter()
            .map(|wd| format!("fifth-{wd}"))
            .collect();
        assert_eq!(
            fifth_weekday_names(&tokens),
            [
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday"
            ]
        );
        assert_eq!(
            last_tokens(&tokens),
            ["last-mon", "last-tue", "last-wed", "last-thu", "last-fri", "last-sat", "last-sun",]
        );
        let odd = vec!["fifth-xyz".to_string(), "last".to_string()];
        assert_eq!(fifth_weekday_names(&odd), ["fifth-xyz", "last"]);
        assert_eq!(last_tokens(&odd), ["last-xyz", "last"]);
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

    /// The weak-webhook-id nudge (ADR-0055) names the service + the id length and why
    /// the length is what matters; its fix names the 32-char floor. `location()` is the
    /// shared `<file>:<line>`.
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
            "Webhook id in `deploy` is 10 characters — the id is the only credential the \
             trigger has"
        );
        assert_eq!(w.card_fix(), "Use a random id of at least 32 characters");
        assert_eq!(
            w.to_string(),
            "afkd.conf:4  Webhook id in `deploy` is 10 characters — the id is the only \
             credential the trigger has  → Use a random id of at least 32 characters",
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

    /// The key-steal warning (keybindings slice 1) names the key + both actions **and**
    /// that the last binding wins in its body; the fix names the two edits that resolve
    /// it. Pins `card_body()`/`card_fix()` (the aligned-card surface) **and** the
    /// `Display` render.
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
            "Key `x` moves from `service_stop` to `service_start` in `overview` — \
             the last binding wins"
        );
        assert_eq!(w.card_fix(), "Drop one binding, or rebind one action");
        assert_eq!(
            w.to_string(),
            "afkd.conf:3  Key `x` moves from `service_stop` to `service_start` in `overview` \
             — the last binding wins  → Drop one binding, or rebind one action",
        );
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
            model: "opus-4-8".to_string(),
            line: 45,
            suggestion: Some("claude-opus-4-8".to_string()),
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":45");
        let stamped = unstamped.with_source_file(PathBuf::from("selfdev.conf"));
        assert_eq!(stamped.location(), "selfdev.conf:45");
    }

    /// The unbundled-skill nudge over the **live** typo (`kanban/commenting`, a
    /// namespaced near-miss of the bundled `kanban`): the body names the skill, the agent
    /// it was declared on, and what a namespaced name actually means — a path under a
    /// skills root, not a child of `kanban` — while the `→` names the file to provide.
    /// Produced with an empty `file` and stamped at the wiring seam, like `UnknownModel`.
    #[test]
    fn unbundled_skill_renders_a_namespaced_definition() {
        let unstamped = ConfigWarning::UnbundledSkill {
            agent: "afkd::discuss".to_string(),
            skill: "kanban/commenting".to_string(),
            origin: SkillOrigin::Definition,
            line: 31,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":31");
        let w = unstamped.with_source_file(PathBuf::from("/home/u/.config/afkd/selfdev.conf"));
        assert_eq!(w.location(), "/home/u/.config/afkd/selfdev.conf:31");
        assert_eq!(
            w.card_body(),
            "Skill `kanban/commenting` in agent `afkd::discuss` is not bundled — a \
             namespaced name is a path under a skills root, not part of the skill `kanban`"
        );
        assert_eq!(
            w.card_fix(),
            "Provide `<root>/kanban/commenting/SKILL.md`, or use a bundled name"
        );
        assert_eq!(
            w.to_string(),
            "/home/u/.config/afkd/selfdev.conf:31  Skill `kanban/commenting` in agent \
             `afkd::discuss` is not bundled — a namespaced name is a path under a skills \
             root, not part of the skill `kanban`  → Provide \
             `<root>/kanban/commenting/SKILL.md`, or use a bundled name",
        );
    }

    /// A **single-segment** name has no namespace to explain, so the body says what the
    /// run will do instead (nothing is staged) and the fix keeps the one `<root>/…`
    /// shape. Driven over a unicode name, to pin that the wording is byte-blind (the name
    /// is interpolated verbatim, never truncated).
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
            "Skill `校閲` in agent `編集者` is not bundled — nothing is staged and the agent \
             improvises"
        );
        assert_eq!(
            w.card_fix(),
            "Provide `<root>/校閲/SKILL.md`, or use a bundled name"
        );
        assert_eq!(
            w.to_string(),
            "afkd.conf:4  Skill `校閲` in agent `編集者` is not bundled — nothing is staged \
             and the agent improvises  → Provide `<root>/校閲/SKILL.md`, or use a bundled \
             name",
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
            format!(
                "Skill `{skill}` in a `run_agent reviewer` override is not bundled — a \
                 namespaced name is a path under a skills root, not part of the skill \
                 `engineering`"
            )
        );
        assert_eq!(
            w.card_fix(),
            format!("Provide `<root>/{skill}/SKILL.md`, or use a bundled name")
        );
        assert!(w.to_string().starts_with("services/review.conf:118  "));
    }

    /// A single-segment **call site** completes the 2×2: the origin decides the prefix,
    /// the namespace decides the tail, and neither shape borrows the other's wording.
    #[test]
    fn unbundled_skill_renders_a_single_segment_call_site() {
        let w = ConfigWarning::UnbundledSkill {
            agent: "reviewer".to_string(),
            skill: "校閲".to_string(),
            origin: SkillOrigin::CallSite,
            line: 12,
            file: PathBuf::from("services/review.conf"),
        };
        assert_eq!(
            w.card_body(),
            "Skill `校閲` in a `run_agent reviewer` override is not bundled — nothing is \
             staged and the agent improvises"
        );
        assert_eq!(
            w.card_fix(),
            "Provide `<root>/校閲/SKILL.md`, or use a bundled name"
        );
    }

    /// The namespace split is on the **first** separator of either spelling, and an
    /// empty name (an edge the walk can hand it) is single-segment, never a panic.
    #[test]
    fn namespace_head_splits_on_the_first_separator_of_either_spelling() {
        assert_eq!(namespace_head("kanban/commenting"), Some("kanban"));
        assert_eq!(namespace_head("a\\b"), Some("a"));
        assert_eq!(namespace_head("a/b/c"), Some("a"));
        assert_eq!(namespace_head("kanban"), None);
        assert_eq!(namespace_head(""), None);
        // A leading separator makes the head empty — still namespaced, still no panic.
        assert_eq!(namespace_head("/x"), Some(""));
    }

    // --- the whole catalogue, walked -------------------------------------------

    /// The variant name of a warning, as the specimen-coverage check's identity.
    ///
    /// The match is **exhaustive on purpose**: a new [`ConfigWarning`] variant fails to
    /// compile here, and its author then adds an arm **and** a specimen to
    /// [`specimens`] below (the count assert alone cannot catch a missing specimen,
    /// only a removed one). Mirrors `error::tests::tag`.
    fn tag(warning: &ConfigWarning) -> &'static str {
        match warning {
            ConfigWarning::UnknownModel { .. } => "UnknownModel",
            ConfigWarning::MonthlyDayOvershoot { .. } => "MonthlyDayOvershoot",
            ConfigWarning::MonthlyOrdinalOvershoot { .. } => "MonthlyOrdinalOvershoot",
            ConfigWarning::AutoInstancesWithoutClaims { .. } => "AutoInstancesWithoutClaims",
            ConfigWarning::WeakWebhookId { .. } => "WeakWebhookId",
            ConfigWarning::KeySteal { .. } => "KeySteal",
            ConfigWarning::UnbundledSkill { .. } => "UnbundledSkill",
            ConfigWarning::Lang { .. } => "Lang",
        }
    }

    /// The number of [`ConfigWarning`] variants [`specimens`] must witness.
    const WARNING_VARIANT_COUNT: usize = 8;

    /// One specimen per [`ConfigWarning`] variant, plus a second (or third) wherever an
    /// arm **branches internally** and words each branch differently: `UnknownModel`
    /// with and without a suggestion, both `MonthlyOrdinalOvershoot` token arities, and
    /// `UnbundledSkill`'s origin × namespaced 2×2 — the 13 worded shapes behind the 8
    /// variants.
    ///
    /// The data is realistic rather than `foo`/`bar` — a CJK skill/agent pair, a
    /// backslash-namespaced long name, a real service name — so a wording that mangles
    /// its operand shows up in the assertions below.
    fn specimens() -> Vec<ConfigWarning> {
        let conf = || PathBuf::from("conf.d/services/媒体-ingest.conf");
        vec![
            ConfigWarning::UnknownModel {
                agent: "媒体-editor".to_string(),
                model: "opus-4-8".to_string(),
                line: 5,
                suggestion: Some("claude-opus-4-8".to_string()),
                file: conf(),
            },
            ConfigWarning::UnknownModel {
                agent: "媒体-editor".to_string(),
                model: "gpt-5".to_string(),
                line: 6,
                suggestion: None,
                file: conf(),
            },
            ConfigWarning::MonthlyDayOvershoot {
                service: "month_end".to_string(),
                days: vec![29, 31],
                line: 7,
                file: conf(),
            },
            ConfigWarning::MonthlyOrdinalOvershoot {
                service: "sweep".to_string(),
                tokens: vec!["fifth-mon".to_string()],
                line: 8,
                file: conf(),
            },
            ConfigWarning::MonthlyOrdinalOvershoot {
                service: "sweep".to_string(),
                tokens: vec!["fifth-mon".to_string(), "fifth-fri".to_string()],
                line: 9,
                file: conf(),
            },
            ConfigWarning::WeakWebhookId {
                service: "deploy".to_string(),
                id_len: 10,
                line: 10,
                file: conf(),
            },
            ConfigWarning::AutoInstancesWithoutClaims {
                service: "媒体-ingest".to_string(),
                kind: "interval".to_string(),
                line: 20,
                file: conf(),
            },
            ConfigWarning::KeySteal {
                key: "ctrl-r".to_string(),
                loser: "reload".to_string(),
                winner: "service_restart".to_string(),
                scope: "overview".to_string(),
                line: 13,
                file: conf(),
            },
            ConfigWarning::UnbundledSkill {
                agent: "編集者".to_string(),
                skill: "校閲".to_string(),
                origin: SkillOrigin::Definition,
                line: 16,
                file: conf(),
            },
            ConfigWarning::UnbundledSkill {
                agent: "afkd::discuss".to_string(),
                skill: "kanban/commenting".to_string(),
                origin: SkillOrigin::Definition,
                line: 17,
                file: conf(),
            },
            ConfigWarning::UnbundledSkill {
                agent: "reviewer".to_string(),
                skill: "engineering\\review/deeply/nested/pull-request-commentary".to_string(),
                origin: SkillOrigin::CallSite,
                line: 18,
                file: conf(),
            },
            ConfigWarning::UnbundledSkill {
                agent: "reviewer".to_string(),
                skill: "校閲".to_string(),
                origin: SkillOrigin::CallSite,
                line: 19,
                file: conf(),
            },
            ConfigWarning::Lang {
                file: PathBuf::from("services/媒体-ingest.afkd"),
                line: 1,
                message: "package 媒体 is never imported".to_string(),
                rendered: "services/媒体-ingest.afkd:1:1: warning: package 媒体 is never \
                           imported\npackage 媒体\n^^^^^^^^^^^\n"
                    .to_string(),
                json: "{}".to_string(),
            },
        ]
    }

    /// ADR-0074's prose convention, walked over **every** variant rather than sampled:
    /// each `card_body`/`card_fix` opens on a capital or a literal, ends without a
    /// period, and carries no contraction — the guard that keeps the next variant from
    /// drifting back. The exact wording of each variant stays the pinned tests' job.
    ///
    /// The fix may be empty (a suggestion-less `UnknownModel`), and is held to the same
    /// line shape when it is not.
    #[test]
    fn every_warning_variant_words_its_card_to_the_prose_convention() {
        let mut seen = std::collections::BTreeSet::new();
        for warning in specimens() {
            let tag = tag(&warning);
            seen.insert(tag);

            let body = warning.card_body();
            assert!(!body.is_empty(), "{tag}: empty card body");
            assert_eq!(body.trim(), body, "{tag}: card body is not trimmed");
            assert!(!body.contains('\n'), "{tag}: multi-line card body: {body}");
            // v2's message keeps its own §18.1 wording (lowercase, like a compiler's): a
            // card shows it as the rendered block, never in the aligned columns.
            if tag != "Lang" {
                assert_card_prose(tag, "card_body", &body);
            }

            let fix = warning.card_fix();
            if !fix.is_empty() {
                assert_eq!(fix.trim(), fix, "{tag}: card fix is not trimmed");
                assert!(!fix.contains('\n'), "{tag}: multi-line card fix: {fix}");
            }
            assert_card_prose(tag, "card_fix", &fix);

            // The `Display` one-liner composes exactly those two cells behind the
            // location — never a third wording.
            let rendered = warning.to_string();
            assert!(rendered.contains(&body), "{tag}: body dropped: {rendered}");
            assert_eq!(
                rendered.contains("  → "),
                !fix.is_empty(),
                "{tag}: the `→` tail must appear iff there is a fix: {rendered}"
            );
        }

        assert_eq!(
            seen.len(),
            WARNING_VARIANT_COUNT,
            "every ConfigWarning variant needs a specimen in `specimens()`; witnessed: {seen:?}"
        );
    }
}
