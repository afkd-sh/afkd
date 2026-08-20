//! Validate a [`Trigger`]'s generic settings into a typed [`GitlabConfig`], and the
//! provider-internal lifecycle vocabulary (ADR-0041).
//!
//! Pure: no I/O, no network. Each trigger factory calls [`issue_config`] /
//! [`mr_review_config`] once at construction, so a bad setting becomes a
//! configuration error (with a source line) before any poll. The two kinds share
//! one config struct where their keys overlap (`base_url`/`project`/`token`/…) and
//! reject against different allow-lists. [`LifecycleAction`] is GitLab vocabulary
//! the core does not own (ADR-0006), parsed with the same flatten-to-leaf approach
//! `crates/gitea` uses.
//!
//! [`Trigger`]: afkd_config::Trigger

use std::time::Duration;

use afkd_config::{DurationSpec, SettingsEntry, SettingsError, SettingsTree, SettingsValue};
use afkd_engine::run_ref::{self, RunRefFault};

/// A lifecycle action performed on an issue/MR at a moment in its life. The
/// settings parser flattens an `on_*` block into a flat, ordered list of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleAction {
    /// Assign the issue/MR to the bot (the token's own user).
    AssignMe,
    /// Clear the issue/MR's assignees (release for a human).
    Unassign,
    /// Add a named label.
    LabelAdd(String),
    /// Remove a named label (by name — never an all-clearing path).
    LabelRemove(String),
    /// Close the issue (`state_event=close`).
    Close,
    /// Post a literal comment on the issue/MR.
    Comment(String),
}

/// A validated GitLab trigger configuration, parsed from the generic settings tree
/// the grammar built for the `trigger gitlab { … }` / `trigger gitlab_mr_review
/// { … }` block. One struct covers the union of both kinds' keys.
///
/// `Debug` is **hand-written** (not derived) so the `token` field never reaches a
/// log/diagnostic: a derived `Debug` would render it verbatim, and this struct is
/// exactly the kind of thing that ends up in a `{:?}` someday.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct GitlabConfig {
    /// The GitLab instance base URL (empty → `https://gitlab.com`; the API lives
    /// under `/api/v4` of it for both cloud and self-managed).
    pub base_url: String,
    /// The project to poll, as a numeric id or a path-with-namespace
    /// (`group/subgroup/widgets`).
    pub project: String,
    /// The personal/project access token (empty when not given).
    pub token: String,
    /// The eligibility source label (issue trigger only; empty when not given).
    pub source_label: String,
    /// Restrict the MR-review trigger to the bot's own MRs (MR trigger only).
    pub author_me: bool,
    /// How many attempts are made per unit; defaults to one.
    pub max_attempts: u32,
    /// How often the forge is polled; defaults to thirty seconds.
    pub poll_interval: DurationSpec,
    /// Actions performed (in order) when work on a unit begins.
    pub on_claim: Vec<LifecycleAction>,
    /// Actions performed when a unit's work finishes successfully.
    pub on_done: Vec<LifecycleAction>,
    /// Actions performed when a unit's work fails.
    pub on_fail: Vec<LifecycleAction>,
}

/// Redact `token` so a `{:?}` of a [`GitlabConfig`] can never spill it into a log
/// line; presence is shown as `<set>`/`<unset>` so the config stays debuggable.
impl std::fmt::Debug for GitlabConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |s: &str| if s.is_empty() { "<unset>" } else { "<set>" };
        f.debug_struct("GitlabConfig")
            .field("base_url", &self.base_url)
            .field("project", &self.project)
            .field("token", &redact(&self.token))
            .field("source_label", &self.source_label)
            .field("author_me", &self.author_me)
            .field("max_attempts", &self.max_attempts)
            .field("poll_interval", &self.poll_interval)
            .field("on_claim", &self.on_claim)
            .field("on_done", &self.on_done)
            .field("on_fail", &self.on_fail)
            .finish()
    }
}

/// The issue trigger's full key set: the shared keys plus `source_label`.
const ALLOWED_ISSUE_KEYS: &[&str] = &[
    "base_url",
    "project",
    "token",
    "source_label",
    "max_attempts",
    "poll_interval",
    "on_claim",
    "on_done",
    "on_fail",
];

/// The MR-review trigger's full key set: the shared keys plus `author_me` (and,
/// notably, **not** `source_label`).
const ALLOWED_MR_KEYS: &[&str] = &[
    "base_url",
    "project",
    "token",
    "author_me",
    "max_attempts",
    "poll_interval",
    "on_claim",
    "on_done",
    "on_fail",
];

/// The subset of [`ALLOWED_ISSUE_KEYS`] an issue trigger's block may write **more than
/// once**: **none**. Every key is single-valued — one repo, one token, one `on_done` —
/// so a repeat is a fault rather than a silently-dropped second line.
const REPEATABLE_ISSUE_KEYS: &[&str] = &[];

/// The subset of [`ALLOWED_MR_KEYS`] an MR-review trigger's block may write **more than
/// once**: **none**. The MR trigger reads no key as a sequence.
const REPEATABLE_MR_KEYS: &[&str] = &[];

/// The subset of both key sets this provider reads as a **duration** (ADR-0028 amendment):
/// the reload compares those by value rather than by spelling, so `poll_interval "60s"` and
/// `poll_interval "1m"` are the same trigger. Every other key stays an opaque scalar whose
/// spelling *is* its identity — a `source_label` named `1m` is not the label named `60s`.
pub const DURATION_KEYS: &[&str] = &["poll_interval"];

/// The lifecycle actions an `on_*` block recognizes.
const LIFECYCLE_KEYS: &[&str] = &[
    "assign_me",
    "unassign",
    "label_add",
    "label_remove",
    "close",
    "comment",
];

/// Every lifecycle key may be written **more than once**: an `on_*` body is a
/// *sequence* of actions, one per entry, so two `label_add` lines add two labels and
/// two `comment` lines post two comments (the folded one-line form is rejected by
/// `label_name`). A const alias of [`LIFECYCLE_KEYS`], so the fact stays true when a
/// new action joins the vocabulary.
const LIFECYCLE_REPEATABLE_KEYS: &[&str] = LIFECYCLE_KEYS;

/// This provider's full settings vocabulary — the sorted union of the issue and
/// MR-review key sets and the `on_*` block's [`LIFECYCLE_KEYS`]. The one queryable
/// surface tooling needs to prove the grammar highlights every GitLab key (the VS
/// Code grammar drift guard); a view of the private tables, not a second copy.
pub fn settings_keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = ALLOWED_ISSUE_KEYS
        .iter()
        .chain(ALLOWED_MR_KEYS)
        .chain(LIFECYCLE_KEYS)
        .copied()
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Validate `settings` into a [`GitlabConfig`] for the **issue** trigger, or report
/// the first bad setting. Allows `source_label`; rejects `author_me`.
pub fn issue_config(settings: &SettingsTree) -> Result<GitlabConfig, SettingsError> {
    settings.reject_unknown(ALLOWED_ISSUE_KEYS, REPEATABLE_ISSUE_KEYS)?;
    let mut cfg = shared_config(settings)?;
    cfg.source_label = settings
        .opt_scalar("source_label")
        .unwrap_or_default()
        .to_string();
    Ok(cfg)
}

/// Validate `settings` into a [`GitlabConfig`] for the **MR-review** trigger, or
/// report the first bad setting. Allows the `author_me` flag; rejects
/// `source_label`.
pub fn mr_review_config(settings: &SettingsTree) -> Result<GitlabConfig, SettingsError> {
    settings.reject_unknown(ALLOWED_MR_KEYS, REPEATABLE_MR_KEYS)?;
    let mut cfg = shared_config(settings)?;
    cfg.author_me = settings.has("author_me");
    Ok(cfg)
}

/// The shared validation body: the keys both kinds carry, plus the "the single
/// `project` target is required and non-empty" rule (there is no `group`/second
/// target, so gitea's `require_exactly_one_target` does not carry over).
fn shared_config(settings: &SettingsTree) -> Result<GitlabConfig, SettingsError> {
    let project = settings
        .opt_scalar("project")
        .unwrap_or_default()
        .to_string();
    require_project(settings, &project)?;
    let cfg = GitlabConfig {
        base_url: settings
            .opt_scalar("base_url")
            .unwrap_or_default()
            .to_string(),
        project,
        token: settings.opt_scalar("token").unwrap_or_default().to_string(),
        source_label: String::new(),
        author_me: false,
        max_attempts: settings.opt_u32("max_attempts", 1)?,
        poll_interval: settings.opt_duration_spec(
            "poll_interval",
            DurationSpec::Fixed(Duration::from_secs(30)),
        )?,
        // `on_claim` runs before any fire, so a `@{run:…}` reference is illegal there
        // (no run facts yet); the terminal moments receive the attempt's real facts.
        on_claim: parse_actions(settings.block("on_claim"), false)?,
        on_done: parse_actions(settings.block("on_done"), true)?,
        on_fail: parse_actions(settings.block("on_fail"), true)?,
    };
    // The forge `token` is required in the config (config → child env, no process-env
    // fallback). Checked LAST, so any earlier fault (unknown key, missing `project`, bad
    // `max_*`/duration) preempts it.
    settings.require_present("token")?;
    Ok(cfg)
}

/// Enforce that the single `project` addressing target is set and non-empty: the
/// trigger polls exactly one project (no group/second target exists).
fn require_project(settings: &SettingsTree, project: &str) -> Result<(), SettingsError> {
    if project.is_empty() {
        Err(SettingsError {
            key: "project".to_string(),
            line: settings_line(settings),
            problem: "a gitlab trigger needs a `project` (numeric id or path-with-namespace)"
                .to_string(),
        })
    } else {
        Ok(())
    }
}

/// The line of the first entry (for a block-level fault), or 0 when empty.
fn settings_line(settings: &SettingsTree) -> usize {
    settings.entries().first().map_or(0, |e| e.line)
}

/// Parse a lifecycle `on_*` block into a flat, ordered list of leaf actions.
///
/// Each entry is a lifecycle action: a bare `assign_me`/`unassign`/`close` flag,
/// or a `label_add`/`label_remove` whose own scalar value names the label. An
/// absent block is an empty list.
/// `run_refs_allowed` is whether this moment receives the run's facts (`true` for
/// `on_done`/`on_fail`, `false` for the pre-run `on_claim`); it gates a `@{run:…}`
/// reference in a `comment` (ADR-0064).
fn parse_actions(
    block: Option<&SettingsTree>,
    run_refs_allowed: bool,
) -> Result<Vec<LifecycleAction>, SettingsError> {
    let Some(tree) = block else {
        return Ok(Vec::new());
    };
    tree.reject_unknown(LIFECYCLE_KEYS, LIFECYCLE_REPEATABLE_KEYS)?;
    let mut actions = Vec::with_capacity(tree.entries().len());
    for entry in tree.entries() {
        let action = match entry.key.as_str() {
            "assign_me" => LifecycleAction::AssignMe,
            "unassign" => LifecycleAction::Unassign,
            "close" => LifecycleAction::Close,
            "label_add" => LifecycleAction::LabelAdd(label_name(entry, "label_add")?),
            "label_remove" => LifecycleAction::LabelRemove(label_name(entry, "label_remove")?),
            "comment" => LifecycleAction::Comment(comment_text(entry, run_refs_allowed)?),
            other => {
                // reject_unknown already guards this, so it is unreachable in
                // practice; fault defensively rather than silently dropping it.
                return Err(SettingsError {
                    key: other.to_string(),
                    line: entry.line,
                    problem: format!("unknown lifecycle action `{other}`"),
                });
            }
        };
        actions.push(action);
    }
    Ok(actions)
}

/// Read a `label_add`/`label_remove` entry's scalar value as the label name, or
/// fault when it is missing.
fn label_name(entry: &SettingsEntry, key: &str) -> Result<String, SettingsError> {
    match &entry.value {
        Some(SettingsValue::Scalar(name)) => Ok(name.clone()),
        _ => Err(SettingsError {
            key: key.to_string(),
            line: entry.line,
            problem: format!("`{key}` expects a label name"),
        }),
    }
}

/// Read a `comment` entry's scalar value as the comment text, or fault when it is
/// missing. An empty string is accepted (the API rejects an empty body — not our
/// business). The text is checked for `@{run:…}` legality (ADR-0064) given
/// `run_refs_allowed`: a run reference in a claim-time comment, or an unknown run
/// key, is a hard `path:line` fault here, never a silent empty string at run end.
/// Substitution itself happens later, in `do_action` against the run's facts.
fn comment_text(entry: &SettingsEntry, run_refs_allowed: bool) -> Result<String, SettingsError> {
    let text = match &entry.value {
        Some(SettingsValue::Scalar(text)) => text.clone(),
        _ => {
            return Err(SettingsError {
                key: "comment".to_string(),
                line: entry.line,
                problem: "`comment` expects a comment".to_string(),
            });
        }
    };
    if let Err(fault) = run_ref::check(&text, run_refs_allowed) {
        return Err(SettingsError {
            key: "comment".to_string(),
            line: entry.line,
            problem: run_ref_problem(fault),
        });
    }
    Ok(text)
}

/// Word a [`RunRefFault`] into a `comment` fault's `problem` (ADR-0064). The `path`
/// half of `path:line` is stamped by the existing `SettingsError → ConfigError`
/// conversion, exactly as `comment`'s other faults are located.
fn run_ref_problem(fault: RunRefFault) -> String {
    match fault {
        RunRefFault::ReservedContext { key } => {
            format!("`@{{run:{key}}}` references the run's facts, but no run happens at claim time")
        }
        RunRefFault::UnknownKey { key } => {
            format!(
                "unknown run fact `{key}` (valid: {})",
                run_ref::KEYS.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The declared duration key is a key **both** triggers actually recognize, so renaming
    /// `poll_interval` cannot leave a stale declaration behind for the reload to canonicalize
    /// (ADR-0028 amendment).
    #[test]
    fn duration_keys_are_a_subset_of_both_allowed_key_sets() {
        assert_eq!(DURATION_KEYS, ["poll_interval"]);
        assert!(DURATION_KEYS.iter().all(|k| ALLOWED_ISSUE_KEYS.contains(k)));
        assert!(DURATION_KEYS.iter().all(|k| ALLOWED_MR_KEYS.contains(k)));
    }

    fn scalar(key: &str, value: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: Some(SettingsValue::Scalar(value.into())),
            block: None,
        }
    }

    fn flag(key: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: None,
            block: None,
        }
    }

    fn block(key: &str, entries: Vec<SettingsEntry>) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 3,
            value: None,
            block: Some(SettingsTree::from_entries(entries)),
        }
    }

    fn tree(entries: Vec<SettingsEntry>) -> SettingsTree {
        SettingsTree::from_entries(entries)
    }

    #[test]
    fn issue_config_reads_scalars_and_defaults() {
        let cfg = issue_config(&tree(vec![
            scalar("base_url", "https://gitlab.example.com"),
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            scalar("source_label", "afkd::ready"),
            scalar("max_attempts", "2"),
            scalar("poll_interval", "1m"),
        ]))
        .expect("valid");
        assert_eq!(cfg.base_url, "https://gitlab.example.com");
        assert_eq!(cfg.project, "group/widgets");
        assert_eq!(cfg.source_label, "afkd::ready");
        assert_eq!(cfg.max_attempts, 2);
        assert_eq!(
            cfg.poll_interval,
            DurationSpec::Fixed(Duration::from_secs(60))
        );
    }

    #[test]
    fn review_config_reads_author_me_flag() {
        let cfg = mr_review_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            flag("author_me"),
        ]))
        .expect("valid");
        assert!(cfg.author_me);
    }

    #[test]
    fn review_rejects_source_label() {
        // `source_label` is an issue-only key; under the MR allow-list it is an
        // unknown setting (not silently ignored).
        let err = mr_review_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("source_label", "afkd::ready"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "source_label");
    }

    #[test]
    fn intake_rejects_author_me() {
        // Symmetric to `review_rejects_source_label`: `author_me` is a review-only
        // key, unknown under the intake allow-list.
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            flag("author_me"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "author_me");
    }

    #[test]
    fn missing_target_faults() {
        // Neither empty nor absent `project` is acceptable — it is the whole target.
        let err = issue_config(&tree(vec![scalar("token", "t")])).unwrap_err();
        assert_eq!(err.key, "project");
        let err = issue_config(&tree(vec![scalar("project", "")])).unwrap_err();
        assert_eq!(err.key, "project");
    }

    #[test]
    fn unknown_key_is_rejected_with_a_hint() {
        let err = issue_config(&tree(vec![scalar("projekt", "x")])).unwrap_err();
        assert_eq!(err.key, "projekt");
        assert!(
            err.problem.contains("did you mean `project`"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn retired_lifecycle_key_is_rejected_without_an_alias() {
        // The claim hook was hard-renamed from the `pick` verb with no back-compat
        // alias, so the retired key must fault as unknown on both entry points. It
        // is assembled from fragments so the retired token does not survive
        // literally in the tree (keeping it grep-clean).
        let verb = "pick";
        let retired = format!("on_{verb}");
        let assert_unknown = |err: SettingsError| {
            assert_eq!(err.key, retired, "retired lifecycle key should be unknown");
            assert!(err.problem.contains("unknown setting"), "{}", err.problem);
        };
        assert_unknown(issue_config(&tree(vec![block(&retired, vec![])])).unwrap_err());
        assert_unknown(mr_review_config(&tree(vec![block(&retired, vec![])])).unwrap_err());
    }

    #[test]
    fn lifecycle_block_parses_in_order_with_label_names() {
        let cfg = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            block(
                "on_claim",
                vec![flag("assign_me"), scalar("label_add", "afkd::claimed")],
            ),
            block(
                "on_fail",
                vec![scalar("label_remove", "afkd::claimed"), flag("unassign")],
            ),
            block(
                "on_done",
                vec![flag("close"), scalar("comment", "handled by afkd")],
            ),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.on_claim,
            vec![
                LifecycleAction::AssignMe,
                LifecycleAction::LabelAdd("afkd::claimed".into()),
            ]
        );
        assert_eq!(
            cfg.on_fail,
            vec![
                LifecycleAction::LabelRemove("afkd::claimed".into()),
                LifecycleAction::Unassign,
            ]
        );
        assert_eq!(
            cfg.on_done,
            vec![
                LifecycleAction::Close,
                LifecycleAction::Comment("handled by afkd".into()),
            ]
        );
    }

    #[test]
    fn comment_without_text_faults() {
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            block("on_done", vec![flag("comment")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert!(err.problem.contains("expects a comment"), "{}", err.problem);
    }

    #[test]
    fn the_run_name_reference_is_terminal_only() {
        // `name` is a POST-run key, so the realistic run-log idiom parses verbatim
        // in a terminal moment and is a hard claim-time fault NAMING the key — the
        // two-set split (ADR-0067) is what keeps those two answers apart.
        let cfg = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            block(
                "on_done",
                vec![scalar(
                    "comment",
                    "log: .afkd/runs/@{service}/@{run:name}/run.log",
                )],
            ),
        ]))
        .expect("valid");
        assert_eq!(
            cfg.on_done,
            vec![LifecycleAction::Comment(
                "log: .afkd/runs/@{service}/@{run:name}/run.log".into()
            )]
        );

        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            block(
                "on_claim",
                vec![scalar(
                    "comment",
                    "log: .afkd/runs/@{service}/@{run:name}/run.log",
                )],
            ),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 3);
        assert!(
            err.problem.contains("`@{run:name}`")
                && err.problem.contains("no run happens at claim time"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn a_run_reference_in_a_claim_comment_faults() {
        // No run at claim time: a `@{run:…}` reference in `on_claim` is a hard fault
        // stamped at the comment's line (ADR-0064).
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            block("on_claim", vec![scalar("comment", "cost @{run:cost}")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert_eq!(err.line, 3);
        assert!(
            err.problem.contains("no run happens at claim time"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn an_unknown_run_key_faults() {
        // An unrecognized run fact is a loud parse fault naming the key and valid set.
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT"),
            block("on_done", vec![scalar("comment", "@{run:bogus}")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "comment");
        assert!(
            err.problem.contains("unknown run fact `bogus`")
                && err.problem.contains("duration, cost, turns, name"),
            "{}",
            err.problem
        );
    }

    #[test]
    fn label_add_without_a_name_faults() {
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            block("on_claim", vec![flag("label_add")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "label_add");
        assert!(err.problem.contains("label name"), "{}", err.problem);
    }

    #[test]
    fn unknown_lifecycle_action_is_rejected() {
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            block("on_claim", vec![flag("teleport")]),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "teleport");
    }

    #[test]
    fn debug_redacts_the_token() {
        // The token must never render verbatim in `{:?}` — only as presence.
        let cfg = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "SECRET-PAT-abc123"),
        ]))
        .expect("valid");
        let shown = format!("{cfg:?}");
        assert!(
            !shown.contains("SECRET-PAT-abc123"),
            "token leaked into Debug: {shown}"
        );
        assert!(shown.contains("<set>"), "presence should show: {shown}");
        // An unset token reads as `<unset>`, not an empty string. A token-less tree can
        // no longer produce a valid config (it is now required), so the redaction is
        // exercised by constructing the config directly with an empty `token`.
        let empty = GitlabConfig::default();
        assert!(format!("{empty:?}").contains("<unset>"));
    }

    #[test]
    fn malformed_max_attempts_faults() {
        let err = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("max_attempts", "lots"),
        ]))
        .unwrap_err();
        assert_eq!(err.key, "max_attempts");
    }

    #[test]
    fn token_is_required_present_ok_absent_faults() {
        // AC F: the forge `token` is required. Present ⇒ Ok; absent ⇒ a `SettingsError`
        // on `token`, reported at the block line (never `0`). The cred check runs LAST,
        // so a bad `max_attempts` preempts an absent token.
        assert!(issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("token", "PAT")
        ]))
        .is_ok());
        let err = issue_config(&SettingsTree::from_entries_at(
            vec![scalar("project", "group/widgets")],
            4,
        ))
        .unwrap_err();
        assert_eq!(err.key, "token");
        assert_eq!(err.line, 4, "the block line, never 0");
        let earlier = issue_config(&tree(vec![
            scalar("project", "group/widgets"),
            scalar("max_attempts", "lots"),
        ]))
        .unwrap_err();
        assert_eq!(earlier.key, "max_attempts");
    }
}
