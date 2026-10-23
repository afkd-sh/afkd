//! The configuration warning type: a non-fatal note that rides beside a config that still
//! loads. Each variant words itself in two cells, [`ConfigWarning::card_body`] (what is
//! wrong) and [`ConfigWarning::card_fix`] (what to type), which `Display` composes into
//! the one canonical line, so presentation layers only print and never re-phrase.

use std::path::PathBuf;

/// A non-fatal note surfaced by a successful configuration load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWarning {
    /// A worker `model` the provider does not recognise. Non-fatal: the value still forwards
    /// verbatim, so a brand-new model works before the list catches up.
    UnknownModel {
        /// Name of the agent the unrecognized `model` was set on.
        agent: String,
        /// The unrecognized model value, verbatim (still forwarded to `--model`).
        model: String,
        /// Line the `model` setting appears on.
        line: usize,
        /// The nearest recognised model, when one is close enough to suggest.
        suggestion: Option<String>,
        /// The source file, empty until stamped at the wiring seam
        /// ([`Self::with_source_file`]).
        file: PathBuf,
    },
    /// A `monthly` `day` list names a day past 28, which some months lack, so `day 31`
    /// silently skips five months a year. Never clamped or shifted.
    MonthlyDayOvershoot {
        /// Name of the service whose `monthly` trigger overshoots.
        service: String,
        /// The overshooting numeric days, sorted ascending.
        days: Vec<u8>,
        /// Line the `day` setting appears on.
        line: usize,
        /// The source file, empty until stamped at the wiring seam.
        file: PathBuf,
    },
    /// A `monthly` `day` list names a fifth ordinal weekday, which some months lack. Its own
    /// variant because which months skip depends on the year, so it names the weekday instead
    /// of a fixed month set.
    MonthlyOrdinalOvershoot {
        /// Name of the service whose `monthly` trigger overshoots.
        service: String,
        /// The overshooting `fifth-<weekday>` tokens, canonically spelled.
        tokens: Vec<String>,
        /// Line the `day` setting appears on.
        line: usize,
        /// The source file, empty until stamped at the wiring seam.
        file: PathBuf,
    },
    /// A service declares `instances auto` behind a trigger that claims no work: each minted
    /// copy runs its own schedule, so the pool adds runs rather than capacity. Non-fatal,
    /// since the mechanism is well-defined either way.
    AutoInstancesWithoutClaims {
        /// Name of the service declaring `instances auto`.
        service: String,
        /// The trigger kind as written.
        kind: String,
        /// Line of the service's block header, what the operator edits.
        line: usize,
        /// The source file, empty until stamped at the wiring seam.
        file: PathBuf,
    },
    /// A `webhook` trigger's `id` is short enough to guess. The id is the capability URL's
    /// secret, so a short one is close to an unauthenticated trigger; afkd only nudges.
    WeakWebhookId {
        /// Name of the service whose `webhook` trigger has a weak id.
        service: String,
        /// The length of the configured id, in characters.
        id_len: usize,
        /// Line the `id` setting appears on.
        line: usize,
        /// The source file, empty until stamped at the wiring seam.
        file: PathBuf,
    },
    /// A `keys { … }` binding took a key already bound to a different action. Overriding is
    /// what a `keys` block is for, but a key silently changing action is worth naming.
    KeySteal {
        /// The stolen key, as written (`ctrl-c`).
        key: String,
        /// The action that lost the key.
        loser: String,
        /// The action that won the key.
        winner: String,
        /// The scope the steal is in (`output.tree`).
        scope: String,
        /// Line of the winning binding.
        line: usize,
        /// The source file the winning `keys` block was written in.
        file: PathBuf,
    },
    /// A `skills` name the compiled-in bundled skills do not carry. A warning, never a fault:
    /// `validate` can prove a name bundled but not absent, since a skills root on the target
    /// host may supply it and `validate` never stats the filesystem. `doctor` fails hard.
    UnbundledSkill {
        /// Name of the agent the skill was declared on.
        agent: String,
        /// The skill name as written.
        skill: String,
        /// Line of the `agent` header.
        line: usize,
        /// The source file, empty until stamped at the wiring seam.
        file: PathBuf,
    },
    /// A warning the language pipeline reports, carried already rendered and displayed as
    /// its §18.1 headline.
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

impl ConfigWarning {
    /// The `<file>:<line>` locating this warning.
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

    /// Stamp `source` as this warning's file: a warning built without knowing its path is
    /// completed at the one wiring seam that owns the root config path.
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

    /// The located-free body for the `validate` findings card: the fault and its
    /// consequence. Sentence case, unless the first token is something the reader wrote.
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
            // A namespaced name reads like a child of its first segment's skill and is not
            // one: a skills root must hold the whole relative path.
            ConfigWarning::UnbundledSkill { agent, skill, .. } => {
                let prefix = format!("Skill `{skill}` in agent `{agent}` is not bundled");
                match namespace_head(skill) {
                    Some(head) => format!(
                        "{prefix} — a namespaced name is a path under a skills root, not part \
                         of the skill `{head}`"
                    ),
                    None => format!("{prefix} — nothing is staged and the agent improvises"),
                }
            }
            ConfigWarning::Lang { message, .. } => message.clone(),
        }
    }

    /// The `→ fix` hint for the findings card, in the imperative; empty only when there is
    /// no near match to suggest.
    pub fn card_fix(&self) -> String {
        match self {
            ConfigWarning::UnknownModel { suggestion, .. } => match suggestion {
                Some(s) => format!("Did you mean `{s}`?"),
                None => String::new(),
            },
            // `last` is the one numeric spelling that never overshoots.
            ConfigWarning::MonthlyDayOvershoot { .. } => {
                "Use `day last` to run on the final day of every month".to_string()
            }
            // Every month has a `last-<wd>`, the always-present twin.
            ConfigWarning::MonthlyOrdinalOvershoot { tokens, .. } => {
                let joined = last_tokens(tokens).join(" ");
                format!("Use `day {joined}` to run in every month")
            }
            // A pool only helps a claim-bearing trigger, so the fix is the count meant.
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

/// The first segment of a namespaced skill name, or `None`; both separators count.
fn namespace_head(skill: &str) -> Option<&str> {
    let head = skill.split(['/', '\\']).next().unwrap_or(skill);
    (head.len() < skill.len()).then_some(head)
}

/// The non-leap month names shorter than the largest overshoot day: `Feb/Apr/Jun/Sep/Nov`
/// for 31, `Feb` alone for 29 or 30. Conservative for a leap February.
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

/// The long weekday names a `fifth-<wd>` token set overshoots on, in token order; a token
/// with an unknown suffix keeps its own spelling.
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

/// The always-present twin of each overshooting token, `fifth-mon` to `last-mon`.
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
    /// The canonical one-line message, `<file>:<line>  <body>  → <fix>`, composed from the
    /// card's own cells so the two cannot drift; the arrow tail is elided with no fix. A
    /// [`ConfigWarning::Lang`] displays as its §18.1 headline instead.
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
            agent: "afkd.discuss".to_string(),
            skill: "kanban/commenting".to_string(),
            line: 31,
            file: PathBuf::new(),
        };
        assert_eq!(unstamped.location(), ":31");
        let w = unstamped.with_source_file(PathBuf::from("/home/u/.config/afkd/selfdev.conf"));
        assert_eq!(w.location(), "/home/u/.config/afkd/selfdev.conf:31");
        assert_eq!(
            w.card_body(),
            "Skill `kanban/commenting` in agent `afkd.discuss` is not bundled — a \
             namespaced name is a path under a skills root, not part of the skill `kanban`"
        );
        assert_eq!(
            w.card_fix(),
            "Provide `<root>/kanban/commenting/SKILL.md`, or use a bundled name"
        );
        assert_eq!(
            w.to_string(),
            "/home/u/.config/afkd/selfdev.conf:31  Skill `kanban/commenting` in agent \
             `afkd.discuss` is not bundled — a namespaced name is a path under a skills \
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
    /// `UnbundledSkill` single-segment, namespaced and backslash-namespaced — the 12
    /// specimens behind the 8 variants.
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
                line: 16,
                file: conf(),
            },
            ConfigWarning::UnbundledSkill {
                agent: "afkd.discuss".to_string(),
                skill: "kanban/commenting".to_string(),
                line: 17,
                file: conf(),
            },
            ConfigWarning::UnbundledSkill {
                agent: "reviewer".to_string(),
                skill: "engineering\\review/deeply/nested/pull-request-commentary".to_string(),
                line: 18,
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
    /// The card body is additionally a single trimmed non-empty line: it is a column in
    /// an aligned card, so a newline or an edge space breaks the layout. The fix may be
    /// empty (a suggestion-less `UnknownModel`), and is held to the same line shape when
    /// it is not.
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
