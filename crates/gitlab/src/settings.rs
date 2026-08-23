//! Validate a [`Trigger`]'s generic settings into a typed [`GitlabConfig`], and wire
//! its lifecycle moments to the shared action vocabulary (ADR-0041).
//!
//! Pure: no I/O, no network. Each trigger factory calls [`issue_config`] /
//! [`mr_review_config`] once at construction, so a bad setting becomes a
//! configuration error (with a source line) before any poll. The two kinds share
//! one config struct where their keys overlap (`base_url`/`project`/`token`/…) and
//! reject against different allow-lists. The [`LifecycleAction`] vocabulary and its
//! parser are the forge triplet's shared ones ([`afkd_forge::lifecycle`]); what this
//! file owns of them is the wiring — which moments exist, and which of them receive
//! the run's facts. The core names no vendor either way (ADR-0006).
//!
//! [`Trigger`]: afkd_config::Trigger

use std::time::Duration;

use afkd_config::{DurationSpec, SettingsError, SettingsTree};
use afkd_forge::lifecycle::{parse_actions, settings_line, LIFECYCLE_KEYS};

/// The lifecycle action vocabulary an `on_*` block is written in — one copy for the
/// three forge vendors, in [`afkd_forge::lifecycle`]. Re-exported so this provider's
/// callers keep naming it `afkd_gitlab::LifecycleAction`; GitLab's own answer to it
/// is the by-id dispatch in [`crate::common`].
pub use afkd_forge::lifecycle::LifecycleAction;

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
    /// How often a claimed issue/MR is re-read **while its run is in flight**, so a
    /// note posted after the brief was written reaches the agent already working
    /// rather than only the item's next fire. `None` — the unset key — runs no mid-run
    /// watch. A range jitters, like `poll_interval`.
    pub follow_comments: Option<DurationSpec>,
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
    "follow_comments",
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
    "follow_comments",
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
pub const DURATION_KEYS: &[&str] = &["poll_interval", "follow_comments"];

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
        // Unset ⇒ no mid-run watch, so a trigger costs exactly what it did before the
        // seam existed. Both kinds read it: an issue and an MR are both conversations.
        follow_comments: settings
            .has("follow_comments")
            .then(|| settings.opt_duration_spec("follow_comments", DurationSpec::default()))
            .transpose()?,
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

#[cfg(test)]
mod tests {
    use super::*;
    // The settings-tree constructors the fixtures below are built from; production no
    // longer names them, since the entry-level parse moved to `afkd_forge::lifecycle`.
    use afkd_config::{SettingsEntry, SettingsValue};

    /// The declared duration key is a key **both** triggers actually recognize, so renaming
    /// `poll_interval` cannot leave a stale declaration behind for the reload to canonicalize
    /// (ADR-0028 amendment).
    #[test]
    fn duration_keys_are_a_subset_of_both_allowed_key_sets() {
        assert_eq!(DURATION_KEYS, ["poll_interval", "follow_comments"]);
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

    /// The half of the lifecycle parse this crate still owns: the **wiring**. The
    /// vocabulary and every fault it can raise belong to `afkd_forge::lifecycle` and are
    /// tested there once; what is only provable here is that each moment reaches that
    /// parser under its own `run_refs_allowed` — `on_claim` runs before any fire, the
    /// terminal pair after one — and that each block lands in its own field, in order.
    #[test]
    fn lifecycle_blocks_wire_each_moment_to_its_run_ref_rule() {
        let terminal = "done in @{run:duration} — log @{run:name}";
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
            block("on_done", vec![flag("close"), scalar("comment", terminal)]),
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
                LifecycleAction::Comment(terminal.into()),
            ]
        );

        // The very same comment is a hard fault at claim time — and on both entry
        // points, since they read `on_claim` through one shared body (ADR-0064).
        for entry_point in [
            issue_config as fn(&SettingsTree) -> Result<GitlabConfig, SettingsError>,
            mr_review_config,
        ] {
            let err = entry_point(&tree(vec![
                scalar("project", "group/widgets"),
                scalar("token", "PAT"),
                block("on_claim", vec![scalar("comment", terminal)]),
            ]))
            .unwrap_err();
            assert_eq!(err.key, "comment");
            assert!(
                err.problem.contains("no run happens at claim time"),
                "{}",
                err.problem
            );
        }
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
